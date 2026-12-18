
param(
    [string]$DllPath = "",
    [uint32]$RequestId = 0x7E0,
    [uint32]$ResponseId = 0x7E8,
    [uint32]$BaudRate = 500000,
    [int]$TimeoutMs = 5000
)

$ErrorActionPreference = "Stop"

# OpenPort J2534 DLL is 32-bit.
if ([Environment]::Is64BitProcess) {
    throw "Run this script using 32-bit Windows PowerShell (SysWOW64)."
}

# Discover the OpenPort J2534 DLL.
if (-not $DllPath) {
    $RegistryPaths = @(
        "HKLM:\SOFTWARE\PassThruSupport.04.04",
        "HKLM:\SOFTWARE\WOW6432Node\PassThruSupport.04.04"
    )

    foreach ($Path in $RegistryPaths) {
        if (Test-Path $Path) {
            foreach ($Key in Get-ChildItem $Path) {
                $Entry = Get-ItemProperty $Key.PSPath

                if (
                    $Entry.Name -match "OpenPort|Tactrix" -or
                    $Entry.FunctionLibrary -match "op20pt32"
                ) {
                    $DllPath = $Entry.FunctionLibrary
                    break
                }
            }
        }

        if ($DllPath) { break }
    }
}

if (-not $DllPath -or -not (Test-Path $DllPath)) {
    throw "OpenPort J2534 DLL not found. Specify -DllPath manually."
}

$DllPath = (Resolve-Path $DllPath).Path

Write-Host "J2534 DLL: $DllPath" -ForegroundColor Cyan

# J2534 API wrapper.
$Source = @"
using System;
using System.Runtime.InteropServices;
using System.Text;

public static class J2534
{
    public const uint ISO15765 = 6;
    public const uint FLOW_CONTROL_FILTER = 3;
    public const uint ISO15765_FRAME_PAD = 0x40;
    public const uint STATUS_NOERROR = 0;
    public const uint ERR_TIMEOUT = 0x09;
    public const uint ERR_BUFFER_EMPTY = 0x10;

    [StructLayout(LayoutKind.Sequential)]
    public struct PASSTHRU_MSG
    {
        public uint ProtocolID;
        public uint RxStatus;
        public uint TxFlags;
        public uint Timestamp;
        public uint DataSize;
        public uint ExtraDataIndex;

        [MarshalAs(UnmanagedType.ByValArray, SizeConst = 4128)]
        public byte[] Data;
    }

    [DllImport(@"$DllPath", CallingConvention = CallingConvention.StdCall)]
    public static extern uint PassThruOpen(
        IntPtr pName, out uint DeviceID);

    [DllImport(@"$DllPath", CallingConvention = CallingConvention.StdCall)]
    public static extern uint PassThruClose(uint DeviceID);

    [DllImport(@"$DllPath", CallingConvention = CallingConvention.StdCall)]
    public static extern uint PassThruConnect(
        uint DeviceID, uint ProtocolID, uint Flags,
        uint BaudRate, out uint ChannelID);

    [DllImport(@"$DllPath", CallingConvention = CallingConvention.StdCall)]
    public static extern uint PassThruDisconnect(uint ChannelID);

    [DllImport(@"$DllPath", CallingConvention = CallingConvention.StdCall)]
    public static extern uint PassThruStartMsgFilter(
        uint ChannelID, uint FilterType,
        ref PASSTHRU_MSG MaskMsg,
        ref PASSTHRU_MSG PatternMsg,
        ref PASSTHRU_MSG FlowControlMsg,
        out uint FilterID);

    [DllImport(@"$DllPath", CallingConvention = CallingConvention.StdCall)]
    public static extern uint PassThruStopMsgFilter(
        uint ChannelID, uint FilterID);

    [DllImport(@"$DllPath", CallingConvention = CallingConvention.StdCall)]
    public static extern uint PassThruWriteMsgs(
        uint ChannelID, ref PASSTHRU_MSG Msg,
        ref uint NumMsgs, uint Timeout);

    [DllImport(@"$DllPath", CallingConvention = CallingConvention.StdCall)]
    public static extern uint PassThruReadMsgs(
        uint ChannelID, ref PASSTHRU_MSG Msg,
        ref uint NumMsgs, uint Timeout);

    [DllImport(@"$DllPath", CallingConvention = CallingConvention.StdCall)]
    public static extern uint PassThruGetLastError(
        StringBuilder ErrorDescription);

    public static PASSTHRU_MSG CreateMessage(
        uint canId, byte[] payload, uint flags)
    {
        PASSTHRU_MSG msg = new PASSTHRU_MSG();

        msg.ProtocolID = ISO15765;
        msg.TxFlags = flags;
        msg.Data = new byte[4128];
        msg.DataSize = (uint)(4 + payload.Length);

        msg.Data[0] = (byte)(canId >> 24);
        msg.Data[1] = (byte)(canId >> 16);
        msg.Data[2] = (byte)(canId >> 8);
        msg.Data[3] = (byte)canId;

        Array.Copy(payload, 0, msg.Data, 4, payload.Length);

        return msg;
    }

    public static PASSTHRU_MSG EmptyMessage()
    {
        PASSTHRU_MSG msg = new PASSTHRU_MSG();
        msg.Data = new byte[4128];
        return msg;
    }
}
"@

if (-not ("J2534" -as [type])) {
    Add-Type -TypeDefinition $Source -Language CSharp
}

function Assert-J2534 {
    param(
        [uint32]$Status,
        [string]$Operation
    )

    if ($Status -ne 0) {
        $ErrorBuffer = New-Object System.Text.StringBuilder 256

        [void][J2534]::PassThruGetLastError($ErrorBuffer)

        throw (
            "{0} failed: 0x{1:X2} - {2}" -f
            $Operation, $Status, $ErrorBuffer.ToString()
        )
    }
}

function Format-Hex {
    param([byte[]]$Bytes)

    return [BitConverter]::ToString($Bytes).Replace("-", " ")
}

function Invoke-Mode09 {
    param([byte]$Mode09PID)

    $Message = [J2534]::CreateMessage(
        $RequestId,
        [byte[]]@(0x09, $Mode09PID),
        [J2534]::ISO15765_FRAME_PAD
    )

    [uint32]$Count = 1

    Write-Host (
        "TX [{0:X3}]: 09 {1:X2}" -f $RequestId, $Mode09PID
    ) -ForegroundColor Yellow

    $Status = [J2534]::PassThruWriteMsgs(
        $ChannelID,
        [ref]$Message,
        [ref]$Count,
        1000
    )

    Assert-J2534 $Status "PassThruWriteMsgs"

    $Timer = [Diagnostics.Stopwatch]::StartNew()

    while ($Timer.ElapsedMilliseconds -lt $TimeoutMs) {
        $Rx = [J2534]::EmptyMessage()
        [uint32]$Count = 1

        $Status = [J2534]::PassThruReadMsgs(
            $ChannelID,
            [ref]$Rx,
            [ref]$Count,
            250
        )

        if (
            $Status -eq [J2534]::ERR_TIMEOUT -or
            $Status -eq [J2534]::ERR_BUFFER_EMPTY
        ) {
            continue
        }

        Assert-J2534 $Status "PassThruReadMsgs"
        Write-Host (
            "RAW RX: Count={0} Protocol={1} RxStatus=0x{2:X8} " +
            "TxFlags=0x{3:X8} DataSize={4} ExtraDataIndex={5} Data={6}" -f
            $Count,
            $Rx.ProtocolID,
            $Rx.RxStatus,
            $Rx.TxFlags,
            $Rx.DataSize,
            $Rx.ExtraDataIndex,
            [BitConverter]::ToString(
                $Rx.Data, 0, [int]$Rx.DataSize
            )
        ) -ForegroundColor DarkCyan

        if ($Count -eq 0 -or $Rx.DataSize -lt 6) {
            continue
        }

        # Ignore transmit indications and ISO-TP start notifications.
        if (($Rx.RxStatus -band 0x0B) -ne 0) {
            continue
        }

        $CanId = (
            ([uint32]$Rx.Data[0] -shl 24) -bor
            ([uint32]$Rx.Data[1] -shl 16) -bor
            ([uint32]$Rx.Data[2] -shl 8) -bor
            ([uint32]$Rx.Data[3])
        )

        if ($CanId -ne $ResponseId) {
            continue
        }

        $End = [int]$Rx.DataSize

        if (
            $Rx.ExtraDataIndex -ge 4 -and
            $Rx.ExtraDataIndex -lt $Rx.DataSize
        ) {
            $End = [int]$Rx.ExtraDataIndex
        }

        if ($End -lt 6) { continue }

        [byte[]]$Payload = $Rx.Data[4..($End - 1)]

        Write-Host (
            "RX [{0:X3}]: {1}" -f
            $CanId, (Format-Hex $Payload)
        ) -ForegroundColor Green

        if (
            $Payload[0] -eq 0x7F -and
            $Payload[1] -eq 0x09 -and
            $Payload.Length -ge 3
        ) {
            # Response pending.
            if ($Payload[2] -eq 0x78) {
                continue
            }

            Write-Warning (
                "Negative response: 0x{0:X2}" -f $Payload[2]
            )

            return $null
        }

        if (
            $Payload[0] -eq 0x49 -and
            $Payload[1] -eq $Mode09PID
        ) {
            return ,$Payload
        }
    }

    Write-Warning (
        "Timeout waiting for Mode 09 PID {0:X2}" -f $Mode09PID
    )

    return $null
}

[uint32]$DeviceID = 0
[uint32]$ChannelID = 0
[uint32]$FilterID = 0

$DeviceOpen = $false
$ChannelOpen = $false
$FilterOpen = $false

try {
    $Status = [J2534]::PassThruOpen(
        [IntPtr]::Zero,
        [ref]$DeviceID
    )

    Assert-J2534 $Status "PassThruOpen"
    $DeviceOpen = $true

    Write-Host "OpenPort connected. Device ID: $DeviceID"

    $Status = [J2534]::PassThruConnect(
        $DeviceID,
        [J2534]::ISO15765,
        0,
        $BaudRate,
        [ref]$ChannelID
    )

    Assert-J2534 $Status "PassThruConnect"
    $ChannelOpen = $true

    Write-Host "ISO15765 channel opened at $BaudRate baud."

    # Match the ECU response CAN ID exactly.
    $Mask = [J2534]::CreateMessage(
        0x000007FF,
        [byte[]]@(),
        [J2534]::ISO15765_FRAME_PAD
    )

    $Pattern = [J2534]::CreateMessage(
        $ResponseId,
        [byte[]]@(),
        [J2534]::ISO15765_FRAME_PAD
    )

    $FlowControl = [J2534]::CreateMessage(
        $RequestId,
        [byte[]]@(),
        [J2534]::ISO15765_FRAME_PAD
    )

    foreach ($Entry in @(
        @{ Name = "Mask"; Message = $Mask },
        @{ Name = "Pattern"; Message = $Pattern },
        @{ Name = "FlowControl"; Message = $FlowControl }
    )) {
        $Msg = $Entry.Message

        Write-Host (
            "{0}: Protocol={1} Flags=0x{2:X8} Size={3} Data={4}" -f
            $Entry.Name,
            $Msg.ProtocolID,
            $Msg.TxFlags,
            $Msg.DataSize,
            [BitConverter]::ToString(
                $Msg.Data, 0, [int]$Msg.DataSize
            )
        )
    }

    Write-Host (
        "PASSTHRU_MSG structure size: {0}" -f
        [Runtime.InteropServices.Marshal]::SizeOf($Mask)
    )
    $Status = [J2534]::PassThruStartMsgFilter(
        $ChannelID,
        [J2534]::FLOW_CONTROL_FILTER,
        [ref]$Mask,
        [ref]$Pattern,
        [ref]$FlowControl,
        [ref]$FilterID
    )

    Assert-J2534 $Status "PassThruStartMsgFilter"
    $FilterOpen = $true

    Write-Host "ISO-TP flow control filter installed."
    Write-Host ""

    # Mode 09 PID 00: supported PIDs.
    Write-Host "=== Supported Mode 09 PIDs ===" -ForegroundColor Cyan

    $Supported = Invoke-Mode09 0x00

    if ($Supported -and $Supported.Length -ge 6) {
        $SupportedPIDs = @()

        for ($i = 0; $i -lt 32; $i++) {
            $ByteIndex = 2 + [int][Math]::Floor($i / 8)
            $BitIndex = 7 - ($i % 8)

            if ($Supported[$ByteIndex] -band (1 -shl $BitIndex)) {
                $SupportedPIDs += ("0x{0:X2}" -f ($i + 1))
            }
        }

        Write-Host "Supported PIDs: $($SupportedPIDs -join ', ')"
    }

    # Mode 09 PID 02: VIN.
    Write-Host ""
    Write-Host "=== Vehicle VIN ===" -ForegroundColor Cyan

    $VinResponse = Invoke-Mode09 0x02
    $VIN = $null

    if ($VinResponse -and $VinResponse.Length -ge 20) {
        $VIN = [Text.Encoding]::ASCII.GetString(
            $VinResponse, 3, 17
        )

        if ($VIN -cmatch '^[A-HJ-NPR-Z0-9]{17}$') {
            Write-Host "VIN: $VIN" -ForegroundColor Green
        }
        else {
            Write-Warning "ECU returned an invalid or unprogrammed VIN."
            Write-Host "Decoded VIN: $VIN"
        }
    }
    elseif ($VinResponse) {
        Write-Warning "VIN response was shorter than expected."
    }

    # Mode 09 PID 04: Calibration ID.
    Write-Host ""
    Write-Host "=== Calibration ID ===" -ForegroundColor Cyan

    $CalResponse = Invoke-Mode09 0x04
    $CalibrationIDs = @()

    if ($CalResponse -and $CalResponse.Length -ge 3) {
        $RecordCount = [int]$CalResponse[2]

        for ($i = 0; $i -lt $RecordCount; $i++) {
            $Offset = 3 + ($i * 16)

            if (($Offset + 16) -gt $CalResponse.Length) {
                break
            }

            $CalID = [Text.Encoding]::ASCII.GetString(
                $CalResponse, $Offset, 16
            ).Trim([char[]]@(0, 32))

            $CalibrationIDs += $CalID

            Write-Host "Calibration ID: $CalID" -ForegroundColor Green
        }
    }

    # Mode 09 PID 06: Calibration Verification Number.
    Write-Host ""
    Write-Host "=== Calibration Verification Number ===" -ForegroundColor Cyan

    $CvnResponse = Invoke-Mode09 0x06
    $CVNs = @()

    if ($CvnResponse -and $CvnResponse.Length -ge 3) {
        $RecordCount = [int]$CvnResponse[2]

        for ($i = 0; $i -lt $RecordCount; $i++) {
            $Offset = 3 + ($i * 4)

            if (($Offset + 4) -gt $CvnResponse.Length) {
                break
            }

            $CVN = [BitConverter]::ToString(
                $CvnResponse, $Offset, 4
            ).Replace("-", "")

            $CVNs += $CVN

            Write-Host "CVN: $CVN" -ForegroundColor Green
        }
    }

    Write-Host ""
    Write-Host "=== ECU Identification Summary ===" -ForegroundColor Cyan

    [PSCustomObject]@{
        VIN            = $VIN
        CalibrationIDs = $CalibrationIDs -join ", "
        CVNs           = $CVNs -join ", "
        RequestCANID   = "0x{0:X3}" -f $RequestId
        ResponseCANID  = "0x{0:X3}" -f $ResponseId
        BaudRate       = $BaudRate
        Protocol       = "ISO15765"
    } | Format-List
}
finally {
    if ($FilterOpen) {
        [void][J2534]::PassThruStopMsgFilter(
            $ChannelID, $FilterID
        )
    }

    if ($ChannelOpen) {
        [void][J2534]::PassThruDisconnect($ChannelID)
    }

    if ($DeviceOpen) {
        [void][J2534]::PassThruClose($DeviceID)
    }

    Write-Host "OpenPort disconnected." -ForegroundColor Cyan
}

