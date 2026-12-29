param([string]$BuildDir = 'target\cua-windows-test')
$ErrorActionPreference = 'Stop'
$helper = [System.IO.Path]::GetFullPath((Join-Path $BuildDir 'agistack-cua-helper.exe'))
$fixture = [System.IO.Path]::GetFullPath((Join-Path $BuildDir 'Fixture.exe'))
$policy = [System.IO.Path]::GetFullPath((Join-Path $BuildDir 'AccessTests.exe'))
& "$PSScriptRoot\build.ps1" -Output $policy -AccessTests
& $policy
if ($LASTEXITCODE -ne 0) { throw 'Windows access policy tests failed.' }
& "$PSScriptRoot\build.ps1" -Output $helper
& "$PSScriptRoot\build.ps1" -Output $fixture -Fixture
$windowTests = [System.IO.Path]::GetFullPath((Join-Path $BuildDir 'WindowTests.exe'))
& "$PSScriptRoot\build.ps1" -Output $windowTests -WindowTests
& $windowTests
if ($LASTEXITCODE -ne 0) { throw 'Window identity checks failed.' }

function Start-FixtureProcess([string]$Path, [string]$Arguments) {
    $config = New-Object System.Diagnostics.ProcessStartInfo
    $config.FileName = $Path
    $config.Arguments = $Arguments
    $config.UseShellExecute = $false
    $config.CreateNoWindow = $true
    $config.RedirectStandardInput = $true
    $config.RedirectStandardOutput = $true
    $config.StandardOutputEncoding = [System.Text.Encoding]::UTF8
    # .NET Framework Process creates an auto-flushed StreamWriter before
    # BaseStream is available. Keep its BOM out of the binary frame header.
    $old = [Console]::InputEncoding
    $utf8 = [System.Text.UTF8Encoding]::new($false)
    if ($config.PSObject.Properties['StandardInputEncoding']) {
        $config.StandardInputEncoding = $utf8
        return [System.Diagnostics.Process]::Start($config)
    }
    try {
        if ($old.GetPreamble().Length -gt 0) { [Console]::InputEncoding = $utf8 }
        return [System.Diagnostics.Process]::Start($config)
    } finally {
        if ($old.GetPreamble().Length -gt 0) { [Console]::InputEncoding = $old }
    }
}

function Read-FixtureLine([string]$Phase, [int]$TimeoutMs = 5000) {
    $line = $app.StandardOutput.ReadLineAsync()
    $done = $line.Wait($TimeoutMs)
    if ($done -and $null -ne $line.Result) { return $line.Result }
    $failure = if ($done) { 'closed stdout' } else { "timed out after $TimeoutMs ms" }
    $app.Refresh()
    $status = if ($app.WaitForExit(100)) { "exit $($app.ExitCode)" } else {
        "running, window=$($app.MainWindowHandle -ne [IntPtr]::Zero)"
    }
    throw "Fixture $Phase $failure (process $($app.Id), $status, last helper request $script:next)"
}

function Send-CuaFixture([string]$Method, [hashtable]$Fields = @{}) {
    $script:next += 1
    $params = $session.Clone()
    foreach ($entry in $Fields.GetEnumerator()) { $params[$entry.Key] = $entry.Value }
    $req = @{ jsonrpc = '2.0'; id = $script:next; method = $Method; params = $params }
    $bytes = [System.Text.Encoding]::UTF8.GetBytes(($req | ConvertTo-Json -Depth 12 -Compress))
    $writer.Write([int]$bytes.Length)
    $writer.Write([byte[]]$bytes, 0, [int]$bytes.Length)
    $writer.Flush()
    return $script:next
}

function Read-CuaFixture([int]$Id, [string]$Method, [string]$ExpectedError = '') {
    try {
        $length = $reader.ReadInt32()
        if ($length -lt 1 -or $length -gt 8388608) { throw 'Unexpected frame size.' }
        $bytes = $reader.ReadBytes($length)
        if ($bytes.Length -ne $length) { throw 'Incomplete frame.' }
    } catch {
        $exitCode = if ($proc.WaitForExit(1500)) { $proc.ExitCode } else { 'running' }
        throw "CUA helper response interrupted at request $Id ($Method), process exit $exitCode"
    }
    $text = [System.Text.Encoding]::UTF8.GetString($bytes)
    if ($text.Contains('synthetic-sentinel')) { throw 'Password field was exposed.' }
    $reply = $text | ConvertFrom-Json
    if ($reply.id -ne $Id -or $reply.jsonrpc -ne '2.0') { throw 'Unexpected response.' }
    if ($ExpectedError) {
        if ($reply.error.data.kind -ne $ExpectedError) {
            throw "Expected $ExpectedError from $Method, received $($reply.error.data.kind)"
        }
        return
    }
    if ($reply.error) { throw "Unexpected error from $Method ($($reply.error.data.kind))" }
    return $reply.result
}

function Invoke-CuaFixture([string]$Method, [hashtable]$Fields = @{}, [string]$ExpectedError = '') {
    $id = Send-CuaFixture $Method $Fields
    return Read-CuaFixture $id $Method $ExpectedError
}

function Get-FixtureElement([string]$Title, [string]$Role) {
    $state = Invoke-CuaFixture 'getState' @{ details = $true }
    # WPF can expose a Button and its text presenter with the same name.
    # The pair of role and name must resolve to exactly one actionable row.
    $named = @($state.elements | Where-Object { $_.title -ceq $Title })
    $rows = @($named | Where-Object { $_.role -eq $Role })
    if ($rows.Count -ne 1 -or $state.truncated) {
        throw "Fixture $Role expected one row, got $($rows.Count), same name $($named.Count), elements $($state.elements.Count), truncated $($state.truncated)"
    }
    return @{ elementId = $rows[0].elementId; snapshotId = $state.snapshotId }
}

function Get-MessageReport([string]$Phase) {
    $app.StandardInput.WriteLine([string]$proc.Id)
    return (Read-FixtureLine $Phase) | ConvertFrom-Json
}

function Get-WindowImage {
    $image = Invoke-CuaFixture 'screenshot'
    if ($image.mimeType -ne 'image/jpeg' -or $image.width -le 0 -or $image.height -le 0 -or
        $image.dataUrl -notmatch '^data:image/jpeg;base64,') { throw 'No WGC JPEG received.' }
    $bytes = [Convert]::FromBase64String($image.dataUrl.Split(',')[1])
    if ($bytes.Length -gt 46080) { throw 'Unbounded inline capture.' }
    $stream = [System.IO.MemoryStream]::new($bytes)
    try {
        $bitmap = [System.Drawing.Bitmap]::new($stream)
        try {
            $pixel = $bitmap.GetPixel([int]($bitmap.Width/2), [int]($bitmap.Height/2))
            if ($bitmap.Width -ne $image.width -or $bitmap.Height -ne $image.height -or
                $pixel.G -lt 140 -or $pixel.R -gt 75 -or $pixel.B -gt 135) {
                throw 'Captured image is not the green child surface.'
            }
        } finally { $bitmap.Dispose() }
    } finally { $stream.Dispose() }
    return $image
}

$session = @{}
$script:next = 0
$app = Start-FixtureProcess $fixture ''
try {
    # Allow for a cold CLR and WPF initialization on a fresh runner. Keep
    # response and cancellation deadlines separate from process startup.
    if ((Read-FixtureLine 'WPF startup' 30000) -ne 'ready') { throw 'Fixture unavailable.' }
    $proc = Start-FixtureProcess $helper '--stdio'
    $writer = [System.IO.BinaryWriter]::new($proc.StandardInput.BaseStream)
    $reader = [System.IO.BinaryReader]::new($proc.StandardOutput.BaseStream)
    $rng = [System.Security.Cryptography.RandomNumberGenerator]::Create()
    $key = New-Object byte[] 32
    $rng.GetBytes($key)
    $secret = [System.BitConverter]::ToString($key).Replace('-', '').ToLowerInvariant()
    $rng.GetBytes($key)
    $nonce = [System.BitConverter]::ToString($key).Replace('-', '').ToLowerInvariant()
    $hello = Invoke-CuaFixture 'initialize' @{ client_api_version = 'AgiStackComputerUseIPC-4'; secret = $secret; nonce = $nonce }
    $mac = New-Object System.Security.Cryptography.HMACSHA256
    $mac.Key = [System.Text.Encoding]::UTF8.GetBytes($secret)
    $proof = $mac.ComputeHash([System.Text.Encoding]::UTF8.GetBytes($nonce))
    if ([System.BitConverter]::ToString($proof).Replace('-', '').ToLowerInvariant() -cne $hello.proof) { throw 'Bad proof.' }
    foreach ($method in @('capabilities', 'requestPermission')) {
        $status = Invoke-CuaFixture $method @{permission = 'accessibility'}
        $expected = @{desktopLocked=$false; accessibility=$true; captureAvailable=$true;
                      screenRecording=$true; systemInput=$false}
        foreach ($field in $expected.Keys) {
            if ($status.$field -isnot [bool] -or $status.$field -ne $expected[$field]) {
                throw "Windows $method failed $field preflight. $($status.recoveryGuidance)"
            }
        }
        if ($status.elevated -isnot [bool]) { throw "Windows $method missing elevation status." }
        if ($status.responsibleProcess.pid -ne $proc.Id) { throw "Windows $method helper PID mismatch." }
    }
    if ((Invoke-CuaFixture 'openSettings' @{permission = 'accessibility'}).opened -ne $false) {
        throw 'Windows helper must not open privacy settings.'
    }
    $session = @{ session_id = 'fixture'; input_mode = 'background' }
    $session.input_generation = (Invoke-CuaFixture 'begin_session').input_generation
    Invoke-CuaFixture 'listApps' @{input_generation = 'wrong'} 'invalid_session'
    if ((Invoke-CuaFixture 'getCapabilities').systemInput) { throw 'System input is unavailable by design.' }
    $candidate = @(Invoke-CuaFixture 'listApps' | Where-Object { $_.pid -eq $app.Id })
    if ($candidate.Count -ne 1) { throw 'Expected one fixture process.' }
    Invoke-CuaFixture 'getApp' @{selector = ("windows.{0}.0" -f $app.Id)} 'app_unavailable'
    Invoke-CuaFixture 'getApp' @{selector = ($candidate[0].id + '.extra')} 'app_unavailable'
    $session.appHandle = (Invoke-CuaFixture 'getApp' @{selector = $candidate[0].id}).appHandle
    $window = @(Invoke-CuaFixture 'listWindows' | Where-Object { $_.title -eq 'CUA fixture' })
    if ($window.Count -ne 1) { throw 'Expected one fixture window.' }
    $session.windowId = $window[0].windowId
    Invoke-CuaFixture 'getState' @{windowId = 'wrong'} 'invalid_window'
    Invoke-CuaFixture 'getInputCapabilities' @{windowId = 'wrong'} 'invalid_window'
    if (-not (Invoke-CuaFixture 'getState' @{maxElements = 1}).truncated) { throw 'Missing truncation.' }
    $snapshot = Invoke-CuaFixture 'getState' @{details = $true}
    $preview = @($snapshot.elements | Where-Object { $_.title -ceq 'Document preview' -and $_.role -eq 'ControlType.Document' })
    if ($preview.Count -ne 1 -or $preview[0].canSetValue -or -not $preview[0].valueTruncated -or
        $preview[0].value -cne ('X' * 256)) { throw 'Expected a bounded, read-only document preview.' }
    $old = Get-FixtureElement 'Apply' 'ControlType.Button'
    $field = Get-FixtureElement 'Test field' 'ControlType.Edit'
    Invoke-CuaFixture 'invoke' $old 'stale_element'
    $field.value = 'Test ' + [char]0x4e2d + [char]0x6587
    if ((Invoke-CuaFixture 'setValue' $field).effect -ne 'matched') { throw 'No confirmed write.' }
    $blocked = Invoke-CuaFixture 'getInputCapabilities'
    if ($blocked.screenshot) { throw 'Protected window allowed capture.' }
    if ($blocked.keyboard.text -or $blocked.keyboard.hold -or $blocked.keyboard.press -or
        $blocked.keyboard.modifiers.Count -ne 0) { throw 'Protected window advertised keyboard input.' }
    Invoke-CuaFixture 'pressKey' @{key = 'a'} 'protected_window'
    Invoke-CuaFixture 'screenshot' @{} 'protected_window'
    $control = Get-FixtureElement 'Apply' 'ControlType.Button'
    if (-not (Invoke-CuaFixture 'invoke' $control).dispatched) { throw 'No press.' }
    if ((Read-FixtureLine 'WPF Apply') -cne ('1|' + $field.value)) { throw 'Application feedback mismatch.' }
    $passwordApp = $app
    $app = Start-FixtureProcess $fixture 'messages'
    if ((Read-FixtureLine 'WinForms startup' 30000) -ne 'ready') { throw 'Message window unavailable.' }
    $candidate = @(Invoke-CuaFixture 'listApps' | Where-Object { $_.pid -eq $app.Id })
    if ($candidate.Count -ne 1) { throw 'Expected one message process.' }
    $selector = $candidate[0].id
    $session.appHandle = (Invoke-CuaFixture 'getApp' @{selector = $selector}).appHandle
    $window = @(Invoke-CuaFixture 'listWindows' | Where-Object { $_.title -eq 'CUA messages' })
    if ($window.Count -ne 1) { throw 'Expected the message window.' }
    $session.windowId = $window[0].windowId
    $cap = Invoke-CuaFixture 'getInputCapabilities'
    if (-not ($cap.keyboard.text -and $cap.keyboard.hold -and $cap.keyboard.press -and
        $cap.keyboard.modifiers.Count -eq 4)) { throw 'Missing keyboard route for message window.' }
    if (-not ($cap.pointer.drag -and $cap.screenshot -and $cap.overlay)) {
        throw 'Run the native fixture on a Windows desktop with WGC and a D3D11 device.'
    }
    Add-Type -AssemblyName System.Drawing
    $before = Get-MessageReport 'initial report'
    Invoke-CuaFixture 'mouseMove' @{x = 10; y = 20} 'screenshot_required'
    Invoke-CuaFixture 'pressKey' @{key = 'a'; useSystemInput = $true} 'unsupported'
    [void](Invoke-CuaFixture 'typeText' @{text = [string][char]0x4e2d})
    [void](Invoke-CuaFixture 'pressKey' @{key = 'k'; modifiers = @('control')})
    [void](Invoke-CuaFixture 'sendKeyEvent' @{key = 'Shift'; direction = 'down'})
    if ((Invoke-CuaFixture 'getHeldInputs').held[0].kind -ne 'key') { throw 'Missing held key.' }
    $scope = $session
    $session = @{ session_id = 'other'; input_mode = 'background' }
    $session.input_generation = (Invoke-CuaFixture 'begin_session').input_generation
    if ((Invoke-CuaFixture 'getHeldInputs').held.Count -ne 0) { throw 'Leaked held state.' }
    $session.appHandle = (Invoke-CuaFixture 'getApp' @{selector = $selector}).appHandle
    $session.windowId = $scope.windowId
    Invoke-CuaFixture 'typeText' @{text = 'forbidden'} 'invalid_window'
    [void](Invoke-CuaFixture 'end_session')
    $session = $scope
    if ((Invoke-CuaFixture 'releaseHeldInputs').released -ne 1) { throw 'Lost key release.' }
    [void](Invoke-CuaFixture 'sendKeyEvent' @{key = 'g'; direction = 'down'})
    $session.appHandle = (Invoke-CuaFixture 'getApp' @{selector = $selector}).appHandle
    [void](Invoke-CuaFixture 'sendKeyEvent' @{key = 'g'; direction = 'up'})
    if ((Invoke-CuaFixture 'getHeldInputs').held.Count -ne 0) { throw 'Lost cross-handle key release.' }
    $image = Get-WindowImage
    # A fresh QuickJS program gets another app handle in the same session.
    $session.appHandle = (Invoke-CuaFixture 'getApp' @{selector = $selector}).appHandle
    $cursor = Invoke-CuaFixture 'mouseMove' @{x = 500; y = 500; relative = $true}
    if ($cursor.systemPointerMoved -or -not $cursor.overlayVisible -or
        $cursor.virtualCursor.width -ne $image.width -or -not (Get-MessageReport 'overlay report').overlay) {
        throw 'Missing transparent, non-activating helper HUD.'
    }
    [void](Invoke-CuaFixture 'toggleMouse' @{direction = 'down'; mouseButton = 'left'})
    if ((Invoke-CuaFixture 'getHeldInputs').held[0].kind -ne 'mouse') { throw 'Missing mouse hold.' }
    $session.appHandle = (Invoke-CuaFixture 'getApp' @{selector = $selector}).appHandle
    [void](Invoke-CuaFixture 'mouseMove' @{x = 45; y = 30})
    [void](Invoke-CuaFixture 'toggleMouse' @{direction = 'up'; mouseButton = 'left'})
    Invoke-CuaFixture 'mouseMove' @{x = 1; y = 1} 'screenshot_required'
    foreach ($button in @('right', 'middle', 'left')) {
        [void](Get-WindowImage)
        $count = if ($button -eq 'left') { 2 } else { 1 }
        [void](Invoke-CuaFixture 'click' @{x = 60; y = 70; mouseButton = $button; clickCount = $count})
    }
    [void](Get-WindowImage)
    [void](Invoke-CuaFixture 'scroll' @{x = 40; y = 35; deltaLinesX = 1; deltaLinesY = 2})
    [void](Get-WindowImage)
    [void](Invoke-CuaFixture 'drag' @{fromX = 25; fromY = 75; toX = 155; toY = 75})
    [void](Get-WindowImage)
    $app.StandardInput.WriteLine('move')
    if ((Read-FixtureLine 'window move') -ne 'moved') { throw 'Fixture failed to move.' }
    Invoke-CuaFixture 'click' @{x = 80; y = 80} 'stale_window'
    $image = Get-WindowImage
    Invoke-CuaFixture 'click' @{x = $image.width; y = 80} 'out_of_bounds'
    [void](Get-WindowImage)
    [void](Invoke-CuaFixture 'sendKeyEvent' @{key = 'Control'; direction = 'down'})
    $baseline = Get-MessageReport 'pre-press report'
    $downs = @($baseline.messages | Where-Object { $_ -eq '201' }).Count
    $ups = @($baseline.messages | Where-Object { $_ -eq '202' }).Count
    $watch = [Diagnostics.Stopwatch]::StartNew()
    $pending = Send-CuaFixture 'click' @{x = 40; y = 55; holdMs = 5000}
    do {
        Start-Sleep -Milliseconds 25
        $seen = @((Get-MessageReport 'long press report').messages | Where-Object { $_ -eq '201' }).Count
        if ($watch.ElapsedMilliseconds -gt 2500) { throw 'Long press did not reach the child HWND.' }
    } while ($seen -le $downs)
    $stop = Send-CuaFixture 'stop_session'
    Read-CuaFixture $pending 'click' 'cancelled'
    [void](Read-CuaFixture $stop 'stop_session')
    if ($watch.ElapsedMilliseconds -ge 4500) { throw 'Stop failed to interrupt a long press.' }
    if ((Invoke-CuaFixture 'getHeldInputs').held.Count -ne 0) { throw 'Stop left held input.' }
    $after = Get-MessageReport 'post-stop report'
    if (@($after.messages | Where-Object { $_ -eq '202' }).Count -ne ($ups + 1)) {
        throw 'Interrupted press did not release exactly once.'
    }
    if ($after.foreground -ne $before.foreground -or $after.x -ne $before.x -or $after.y -ne $before.y) {
        throw 'Foreground or physical cursor changed. Rerun on an idle test desktop.'
    }
    foreach ($msg in @('102-20013', '100-17', '100-75', '101-75', '101-17', '100-16', '101-16', '100-71', '101-71',
        '201', '202', '203', '204', '205', '207', '208', '20a--240', '20e-120', 'drag-45', 'drag-155')) {
        if ($after.messages -notcontains $msg) { throw "Fixture never received $msg" }
    }
    if (@($after.messages | Where-Object { $_ -eq '101-17' }).Count -ne 2) {
        throw 'Stop failed to release Control or sent duplicate releases.'
    }
    [void](Invoke-CuaFixture 'end_session')
    Invoke-CuaFixture 'getCapabilities' @{} 'invalid_session'
    Write-Output 'Passed UI Automation, protected capture, WGC, child HWND input, HUD and cleanup checks.'
}
finally {
    if ($writer) { $writer.Close() }
    if ($proc -and -not $proc.WaitForExit(2000)) { $proc.Kill() }
    if ($passwordApp -and -not $passwordApp.HasExited) { $passwordApp.Kill() }
    if (-not $app.HasExited) { $app.Kill() }
}
