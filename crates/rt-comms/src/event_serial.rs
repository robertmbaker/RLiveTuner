//! Windows OpenPort serial backend using overlapped I/O.
use crate::openport::OpenportTransport;
use std::{
    fs::{File, OpenOptions},
    io,
    os::windows::{
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    ptr,
    time::Duration,
};
use windows_sys::Win32::{
    Devices::Communication::{
        COMMTIMEOUTS, COMSTAT, ClearCommError, DCB, GetCommState, NOPARITY, ONESTOPBIT,
        PURGE_RXCLEAR, PurgeComm, SetCommState, SetCommTimeouts,
    },
    Foundation::{ERROR_IO_PENDING, WAIT_TIMEOUT},
    Storage::FileSystem::{FILE_FLAG_OVERLAPPED, ReadFile, WriteFile},
    System::{
        IO::{CancelIoEx, GetOverlappedResult, GetOverlappedResultEx, OVERLAPPED},
        Threading::CreateEventW,
    },
};

pub(crate) struct EventSerial {
    port: File,
    event: OwnedHandle,
    buffered: Vec<u8>,
}

impl EventSerial {
    pub(crate) fn open(path: &str) -> io::Result<Self> {
        let path = if path.starts_with('\\') {
            path.to_owned()
        } else {
            format!(r"\\.\{path}")
        };
        let port = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .custom_flags(FILE_FLAG_OVERLAPPED)
            .open(path)?;
        let h = port.as_raw_handle();
        let mut dcb = DCB {
            DCBlength: size_of::<DCB>() as u32,
            ..Default::default()
        };
        // SAFETY: h is a live COM handle, and dcb is a valid writable DCB.
        if unsafe { GetCommState(h, &mut dcb) } == 0 {
            return Err(io::Error::last_os_error());
        }
        dcb.BaudRate = 115200;
        dcb.ByteSize = 8;
        dcb.Parity = NOPARITY;
        dcb.StopBits = ONESTOPBIT;
        dcb._bitfield = 1; // binary mode, no flow control or byte substitutions
        // Return immediately if bytes are already queued, or on first arrival.
        let timeouts = COMMTIMEOUTS {
            ReadIntervalTimeout: u32::MAX,
            ReadTotalTimeoutMultiplier: u32::MAX,
            ReadTotalTimeoutConstant: 1000,
            WriteTotalTimeoutConstant: 1000,
            ..Default::default()
        };
        // SAFETY: each call uses the live COM handle and an initialized structure.
        if unsafe { SetCommState(h, &dcb) } == 0 || unsafe { SetCommTimeouts(h, &timeouts) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: create an unnamed manual-reset event with default security.
        let event = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a successful CreateEventW returns an owned handle.
        let event = unsafe { OwnedHandle::from_raw_handle(event) };
        Ok(Self {
            port,
            event,
            buffered: Vec::new(),
        })
    }

    fn transfer(
        &mut self,
        read: Option<&mut [u8]>,
        write: &[u8],
        timeout_ms: u32,
    ) -> io::Result<usize> {
        let h = self.port.as_raw_handle();
        let mut ov = OVERLAPPED {
            hEvent: self.event.as_raw_handle(),
            ..Default::default()
        };
        // Windows may write completion status until the request is drained.
        // Do not form Rust references to this storage while I/O is pending.
        let ov = &raw mut ov;
        // Keep the slice reference live through the completion/cancellation wait.
        let ok = match read.as_ref() {
            Some(_) => {
                let buf = read.unwrap();
                // SAFETY: buffer and OVERLAPPED stay valid until the I/O is drained below.
                unsafe { ReadFile(h, buf.as_mut_ptr(), buf.len() as u32, ptr::null_mut(), ov) }
            }
            // SAFETY: slice and OVERLAPPED stay valid until completion.
            None => unsafe {
                WriteFile(h, write.as_ptr(), write.len() as u32, ptr::null_mut(), ov)
            },
        };
        if ok == 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
                return Err(e);
            }
        }
        let mut n = 0;
        // SAFETY: the handle and OVERLAPPED are those used for this operation.
        if unsafe { GetOverlappedResultEx(h, ov, &mut n, timeout_ms, 0) } != 0 {
            return Ok(n as usize);
        }
        let err = io::Error::last_os_error();
        // SAFETY: cancellation can race with completion. Always drain before
        // releasing the OVERLAPPED or the borrowed buffer.
        unsafe {
            CancelIoEx(h, ov);
            if GetOverlappedResult(h, ov, &mut n, 1) != 0 {
                return Ok(n as usize);
            }
        }
        if err.raw_os_error() == Some(WAIT_TIMEOUT as i32) {
            Err(io::Error::new(io::ErrorKind::TimedOut, err))
        } else {
            Err(err)
        }
    }

    fn read_bytes(&mut self, max: usize, timeout_ms: u32) -> io::Result<Vec<u8>> {
        let mut bytes = vec![0; max];
        let n = self.transfer(Some(&mut bytes), &[], timeout_ms)?;
        bytes.truncate(n);
        Ok(bytes)
    }
}

impl OpenportTransport for EventSerial {
    fn uses_event_io(&self) -> bool {
        true
    }

    fn write_bytes(&mut self, data: &[u8]) -> io::Result<usize> {
        self.transfer(None, data, 1000)
    }

    fn read_avail(&mut self, max: usize) -> io::Result<Vec<u8>> {
        if !self.buffered.is_empty() {
            return Ok(self
                .buffered
                .drain(..max.min(self.buffered.len()))
                .collect());
        }
        let mut errors = 0;
        let mut stat = COMSTAT::default();
        // SAFETY: live COM handle and valid output storage.
        if unsafe { ClearCommError(self.port.as_raw_handle(), &mut errors, &mut stat) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let count = max.min(stat.cbInQue as usize);
        if count == 0 {
            Ok(Vec::new())
        } else {
            self.read_bytes(count, 50)
        }
    }

    fn wait_input(&mut self, timeout: Duration) -> Option<io::Result<bool>> {
        if timeout.is_zero() || !self.buffered.is_empty() {
            return Some(Ok(!self.buffered.is_empty()));
        }
        let ms = timeout.as_millis().max(1).min(1000) as u32;
        Some(match self.read_bytes(4096, ms) {
            Ok(bytes) => {
                self.buffered = bytes;
                Ok(!self.buffered.is_empty())
            }
            Err(e) if e.kind() == io::ErrorKind::TimedOut => Ok(false),
            Err(e) => Err(e),
        })
    }

    fn clear_input(&mut self) {
        self.buffered.clear();
        // SAFETY: there is no pending I/O outside transfer().
        unsafe {
            PurgeComm(self.port.as_raw_handle(), PURGE_RXCLEAR);
        }
    }
}
