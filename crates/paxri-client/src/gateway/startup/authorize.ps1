$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
try {
    $user = [Security.Principal.WindowsIdentity]::GetCurrent()
    $env:PAXRI_TASK_SID = $user.User.Value
    $system = $env:PAXRI_STARTUP_MODE -eq 'system' -or $env:PAXRI_PREVIOUS_MODE -eq 'system'
    $admin = ([Security.Principal.WindowsPrincipal]::new($user)).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
    if ($system -and !$admin) {
        # A UAC credential prompt can select another administrator. Keep the original
        # account for the task. Only the fixed registration script runs elevated.
        $setup = foreach ($key in @('PAXRI_TASK_SID', 'PAXRI_STARTUP_TASK', 'PAXRI_STARTUP_MODE',
            'PAXRI_PREVIOUS_MODE', 'PAXRI_STARTUP_EXE', 'PAXRI_STARTUP_ARGS', 'PAXRI_BOOT_SOURCE', 'PAXRI_BOOT_ARGS')) {
            $data = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes([Environment]::GetEnvironmentVariable($key)))
            "[Environment]::SetEnvironmentVariable('$key', [Text.Encoding]::Unicode.GetString([Convert]::FromBase64String('$data')))"
        }
        $encoded = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes(($setup -join "`n") + "`n" + $registration.ToString()))
        $process = Start-Process -FilePath (Join-Path $PSHOME 'powershell.exe') -Verb RunAs -Wait -PassThru -WindowStyle Hidden -ArgumentList @('-NoProfile','-NonInteractive','-EncodedCommand',$encoded)
        if ($process.ExitCode -ne 0) { throw 'Administrator could not update the Windows startup task.' }
    } else {
        & $registration
    }
} catch {
    [Console]::Error.WriteLine($_.Exception.Message)
    exit 1
}
exit 0
