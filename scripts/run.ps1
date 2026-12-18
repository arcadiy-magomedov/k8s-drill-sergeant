param(
    [Parameter(ValueFromRemainingArguments = $true)]
    [string[]] $TrainerArguments
)

$ErrorActionPreference = 'Stop'
$ProjectRoot = Split-Path -Parent $PSScriptRoot
$Distro = if ($env:KDS_WSL_DISTRO) { $env:KDS_WSL_DISTRO } else { 'Ubuntu' }
& wsl.exe -d $Distro --cd $ProjectRoot -- bash scripts/run-wsl.sh @TrainerArguments
exit $LASTEXITCODE
