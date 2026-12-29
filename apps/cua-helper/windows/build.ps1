param([Parameter(Mandatory=$true)][string]$Output, [switch]$Fixture, [switch]$WindowTests)
$ErrorActionPreference = 'Stop'
$framework = [System.Runtime.InteropServices.RuntimeEnvironment]::GetRuntimeDirectory()
if (-not (Test-Path -LiteralPath (Join-Path $framework 'csc.exe'))) {
    throw 'Use Windows PowerShell 5.1 and .NET Framework 4.8 with WPF installed.'
}
$destination = [System.IO.Path]::GetFullPath($Output)
[void][System.IO.Directory]::CreateDirectory([System.IO.Path]::GetDirectoryName($destination))
$files = @('Program.cs', 'Incoming.cs', 'Desktop.cs', 'Snapshot.cs', 'WindowFrame.cs', 'VirtualInput.cs',
    'WindowCapture.cs', 'AgentCursor.cs')
$wpf = @('WindowsBase', 'UIAutomationClient', 'UIAutomationTypes')
if ($Fixture) {
    $files = @('Fixture.cs')
    $wpf = @('WindowsBase', 'PresentationFramework', 'PresentationCore')
}
$arguments = @('/nologo', '/target:exe', '/optimize+', '/warnaserror+', '/langversion:5',
    "/out:$destination", '/r:System.Web.Extensions.dll', '/r:System.Drawing.dll', '/r:System.Windows.Forms.dll')
if ($WindowTests) {
    $files += 'WindowTests.cs'
    $arguments += '/main:AgiStack.Cua.WindowTests'
}
if ($Fixture) {
    $arguments += '/r:System.Xaml.dll'
} else {
    # WinRT contracts for capture, Direct3D and SoftwareBitmap. No native DLL
    # deployment, SDK download or in-process PowerShell execution is required.
    $runtime = [Reflection.Assembly]::Load('System.Runtime, Version=4.0.0.0, Culture=neutral, PublicKeyToken=b03f5f7f11d50a3a')
    $arguments += '/r:' + $runtime.Location
    $metadata = Join-Path $env:windir 'System32\WinMetadata'
    foreach ($contract in @('Foundation', 'Graphics', 'Storage')) {
        $path = Join-Path $metadata "Windows.$contract.winmd"
        if (-not (Test-Path -LiteralPath $path)) { throw 'Windows 10 2004+ WinMetadata is required.' }
        $arguments += '/r:' + $path
    }
}
foreach ($library in $wpf) {
    $arguments += '/r:' + (Join-Path $framework "WPF\$library.dll")
}
foreach ($file in $files) {
    $arguments += Join-Path $PSScriptRoot $file
}
& (Join-Path $framework 'csc.exe') @arguments
if ($LASTEXITCODE -ne 0) { throw 'Could not compile the Windows Computer Use helper or test fixture.' }
