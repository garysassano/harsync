# Runs the tests on Windows as an account that may not create symlinks, like most people's.
# GitHub's runners are elevated, where a symlink always works and hides code that needs one.
#
# For CI only: it turns Developer Mode off and leaves a local user behind.
$ErrorActionPreference = 'Stop'
if (-not $env:CI) { throw 'This changes the machine it runs on, so it only runs in CI.' }

$key = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\AppModelUnlock'
New-Item $key -Force | Out-Null
Set-ItemProperty $key AllowDevelopmentWithoutDevLicense 0 -Type DWord

$user = 'harsync-test'
$password = "Aa1!$([guid]::NewGuid())"
New-LocalUser $user -Password (ConvertTo-SecureString $password -AsPlainText -Force) | Out-Null
Add-LocalGroupMember -SID S-1-5-32-545 -Member $user # Users

$folder = Join-Path $env:RUNNER_TEMP 'standard-user'
New-Item -ItemType Directory $folder | Out-Null
icacls $folder /grant "${user}:(OI)(CI)F" /Q | Out-Null
icacls (Get-Location) /grant "${user}:(OI)(CI)RX" /T /C /Q | Out-Null

function Invoke-AsStandardUser([string]$Program, [string[]]$Arguments, [string]$Directory = $folder) {
  $start = [Diagnostics.ProcessStartInfo]::new($Program)
  $Arguments | ForEach-Object { $start.ArgumentList.Add($_) }
  $start.WorkingDirectory = $Directory
  $start.UserName = $user
  $start.PasswordInClearText = $password
  $start.LoadUserProfile = $true
  $start.UseShellExecute = $false
  $start.RedirectStandardOutput = $true
  $start.RedirectStandardError = $true
  foreach ($name in 'USERPROFILE', 'HOME', 'APPDATA', 'LOCALAPPDATA', 'TEMP', 'TMP') { $start.Environment[$name] = $folder }
  $start.Environment['HARSYNC_TEST_EXPECTS_NO_SYMLINKS'] = '1'
  $process = [Diagnostics.Process]::Start($start)
  $errors = $process.StandardError.ReadToEndAsync()
  $output = $process.StandardOutput.ReadToEnd()
  $process.WaitForExit()
  Write-Host $output $errors.Result
  $process.ExitCode
}

# The junction shows that the folder is writable, so only the missing right can stop the symlink.
Set-Content "$folder\file" 'x'
New-Item -ItemType Directory "$folder\target" | Out-Null
if ((Invoke-AsStandardUser cmd.exe '/c', 'mklink', '/J', 'junction', 'target') -ne 0) { throw 'The standard user cannot create a junction.' }
if ((Invoke-AsStandardUser cmd.exe '/c', 'mklink', 'symlink', 'file') -eq 0) { throw 'The standard user can create a symlink, so this job would prove nothing.' }

$programs = cargo test --locked --no-run --message-format json | ConvertFrom-Json | Where-Object { $_.executable -and $_.profile.test }
if ($LASTEXITCODE -ne 0 -or -not $programs) { throw 'The tests did not build.' }
# Again, now that the build has added files.
icacls (Join-Path (Get-Location) 'target') /grant "${user}:(OI)(CI)RX" /T /C /Q | Out-Null
$failed = foreach ($program in $programs) {
  Write-Host "::group::$($program.target.name) ($($program.target.kind))"
  $code = Invoke-AsStandardUser $program.executable -Arguments @() -Directory (Split-Path $program.manifest_path)
  Write-Host '::endgroup::'
  if ($code -ne 0) { "$($program.target.name) ($($program.target.kind))" }
}
if ($failed) { throw "Failed without the right to create symlinks: $($failed -join ', ')" }
