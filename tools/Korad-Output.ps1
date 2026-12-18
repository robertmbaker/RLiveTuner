
param(
    [Parameter(Mandatory = $true)]
    [ValidateSet("On", "Off")]
    [string]$State
)

$port = [System.IO.Ports.SerialPort]::new(
    "COM7",
    9600,
    [System.IO.Ports.Parity]::None,
    8,
    [System.IO.Ports.StopBits]::One
)

$port.Handshake = [System.IO.Ports.Handshake]::None
$port.WriteTimeout = 2000

try {
    $port.Open()

    $command = if ($State -eq "On") { "OUT1" } else { "OUT0" }

    # Korad protocol uses raw ASCII without a newline.
    $port.Write($command)

    Write-Host "Power supply output: $State"
}
finally {
    if ($port.IsOpen) {
        $port.Close()
    }
    $port.Dispose()
}
