# Read the active kernel policy, independent of BCD store access.
Add-Type -Name CodeIntegrity -Namespace CI -MemberDefinition @'
[DllImport("ntdll.dll")]
public static extern int NtQuerySystemInformation(
    int infoClass, [In, Out] uint[] info, uint size, IntPtr returned);
'@
$info = [uint32[]]@(8, 0)
$systemCodeIntegrityInformation = 103
$status = [CI.CodeIntegrity]::NtQuerySystemInformation($systemCodeIntegrityInformation, $info, 8, [IntPtr]::Zero)
if ($status -ne 0) { throw "SystemCodeIntegrityInformation failed ($status)" }
"CodeIntegrityOptions = 0x{0:X}" -f $info[1]
# CODEINTEGRITY_OPTION_ENABLED = 1, CODEINTEGRITY_OPTION_TESTSIGN = 2.
if (($info[1] -band 3) -ne 1) {
  Write-Output "::warning::Windows is accepting test signatures or integrity checks are disabled"
} else {
  Write-Output "Kernel code integrity enabled, test signing disabled"
}

cargo test --locked -p win-drv stage_signed_packages_without_hardware -- --ignored
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
foreach ($cat in Get-ChildItem resources/drivers/winusb/*/*.cat) {
  $signature = Get-AuthenticodeSignature -LiteralPath $cat.FullName
  Write-Output "$($cat.Name) - $($signature.Status)"
  if ($signature.Status -ne 'Valid') { throw "$cat - $($signature.StatusMessage)" }
}
