
param(
    [Parameter(Mandatory = $true)]
    [ValidateSet("On", "Off")]
    [string]$State
)

$port = [System.IO.Ports.SerialPort]::new(
    "COM5",
    9600,
    [System.IO.Ports.Parity]::None,
    8,
    [System.IO.Ports.StopBits]::One
)

$port.Handshake = [System.IO.Ports.Handshake]::None
$port.WriteTimeout = 2000

try {
    $port.Open()

    [byte[]]$command = if ($State -eq "On") {
        @(0xA0, 0x01, 0x01, 0xA2)
    }
    else {
        @(0xA0, 0x01, 0x00, 0xA1)
    }

    $port.Write($command, 0, $command.Length)

    Write-Host "Relay output: $State"
}
finally {
    if ($port.IsOpen) {
        $port.Close()
    }
    $port.Dispose()
}
