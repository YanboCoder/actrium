param(
    [string] $Workspace,
    [string] $Cmake = 'cmake',
    [string] $WindowsSdkVersion = '10.0.26100.0'
)

$ErrorActionPreference = 'Stop'
$repo = (Resolve-Path (Join-Path $PSScriptRoot '../..')).Path
# RNW 0.81.4 provides TextInput TSF support. Build from source to fix its DPI conversion.
$rnwVersion = '0.81.4'
$reactNativeVersion = '0.81.5'
if (-not $Workspace) { $Workspace = Join-Path $repo "target/windows-rnw-helper-$rnwVersion" }
$work = (New-Item -Path $Workspace -ItemType Directory -Force).FullName
$name = 'ActriumRnwHelper'
$vsArgs = @('-latest', '-products', '*', '-requires', 'Microsoft.VisualStudio.Component.VC.Tools.x86.x64',
    '-find', 'MSBuild\Current\Bin\amd64\MSBuild.exe')
$msbuild = & "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe" @vsArgs
if (-not $msbuild) { throw 'Visual Studio x64 C++ Build Tools and MSBuild are required.' }

function Invoke-Checked([string] $command, [string[]] $arguments) {
    & $command @arguments | ForEach-Object { Write-Host $_ }
    if ($LASTEXITCODE -ne 0) { throw "$command failed with exit code $LASTEXITCODE." }
}

function Update-TextInputCoordinates([string] $sourceRoot) {
    $path = Join-Path $sourceRoot 'Microsoft.ReactNative/Fabric/Composition/TextInput/WindowsTextInputComponentView.cpp'
    $source = [IO.File]::ReadAllText($path)
    # RichEdit's points are physical pixels relative to the island. The RNW
    # coordinate converter takes or returns logical points on the island side.
    $screenPoint = 'auto screenpt = root->ConvertLocalToScreen({pt.X / scale, pt.Y / scale});'
    $toScreen = 'const float scale = m_outer->m_layoutMetrics.pointScaleFactor;' + [Environment]::NewLine +
        '    ' + $screenPoint
    $changes = [ordered]@{
        'auto localpt = m_outer->ScreenToLocal(pt);' = 'auto localpt = root->ConvertScreenToLocal(pt);'
        'lppt->x = static_cast<LONG>(localpt.X);' = 'lppt->x = static_cast<LONG>(localpt.X * m_outer->m_layoutMetrics.pointScaleFactor);'
        'lppt->y = static_cast<LONG>(localpt.Y);' = 'lppt->y = static_cast<LONG>(localpt.Y * m_outer->m_layoutMetrics.pointScaleFactor);'
    }
    # RichEdit can request coordinates as the input view or its island detaches.
    $rootCheck = [Environment]::NewLine + (@(
        '    auto *root = m_outer->rootComponentView();'
        '    if (!root || !root->ReactNativeIsland()) {'
        '      return FALSE;'
        '    }'
    ) -join [Environment]::NewLine)
    foreach ($direction in 'ScreenToClient', 'ClientToScreen') {
        $signature = "BOOL Tx$direction(LPPOINT lppt) override {"
        $changes[$signature] = $signature + $rootCheck
    }
    # Existing Helper workspaces may already have the earlier DPI-only patch.
    $dpiOnlyPoint = 'auto screenpt = m_outer->LocalToScreen({pt.X / scale, pt.Y / scale});'
    if ($source.Contains($dpiOnlyPoint)) {
        $changes[$dpiOnlyPoint] = $screenPoint
    } else {
        $changes['auto screenpt = m_outer->LocalToScreen(pt);'] = $toScreen
    }
    $updated = $source
    foreach ($before in $changes.Keys) {
        $after = $changes[$before]
        if ($updated.Contains($after)) { continue }
        if ($updated.IndexOf($before, [StringComparison]::Ordinal) -lt 0 -or
            $updated.IndexOf($before, [StringComparison]::Ordinal) -ne $updated.LastIndexOf($before, [StringComparison]::Ordinal)) {
            throw "The TextInput coordinate patch does not match RNW $rnwVersion."
        }
        $updated = $updated.Replace($before, $after)
    }
    if ($updated -cne $source) { [IO.File]::WriteAllText($path, $updated) }
}

Push-Location -LiteralPath $work
try {
    if (-not (Test-Path 'node_modules/react-native-windows') -or -not (Test-Path 'node_modules/markdown-it')) {
        if (-not (Test-Path 'package.json')) {
            @{ name = 'actrium-rnw-helper'; private = $true; version = '1.0.0' } |
                ConvertTo-Json | Set-Content -LiteralPath 'package.json'
        }
        Invoke-Checked npm @('--prefix', $work, 'install', '--ignore-scripts', '--no-audit', '--no-fund', '--save-exact',
            'react@19.1.0', "react-native@$reactNativeVersion", "react-native-windows@$rnwVersion",
            "@react-native/metro-config@$reactNativeVersion", "@react-native/babel-preset@$reactNativeVersion",
            '@babel/core', '@react-native-community/cli@20.0.0', 'markdown-it@14.1.0')
    }
    $installedRnw = Get-Content -LiteralPath 'node_modules/react-native-windows/package.json' -Raw | ConvertFrom-Json
    if ($installedRnw.version -ne $rnwVersion) {
        throw "The Helper workspace contains RNW $($installedRnw.version). Use a fresh workspace for RNW $rnwVersion."
    }
    $cli = 'node_modules/react-native/cli.js'
    $project = "windows/$name/$name.vcxproj"
    if (-not (Test-Path $project)) {
        Invoke-Checked node @($cli, 'init-windows', '--template', 'cpp-app', '--name', $name,
            '--namespace', $name, '--overwrite', '--no-telemetry')
    }
    $rnwSource = (Resolve-Path -LiteralPath 'node_modules/react-native-windows').Path
    Update-TextInputCoordinates $rnwSource
    $rnw = Join-Path $rnwSource 'Microsoft.ReactNative.Cxx'
    # RNW's source project references must inherit the Helper's x64 platform.
    $solution = "windows/$name.sln"
    $buildArgs = @($solution, '-restore', '-p:RestorePackagesConfig=true', '-p:UseExperimentalNuget=false',
        "-t:$name", '-p:Configuration=Release', '-p:Platform=x64',
        '-p:ShouldUnsetParentConfigurationAndPlatform=false',
        '-p:PlatformToolset=v143', "-p:WindowsTargetPlatformVersion=$WindowsSdkVersion",
        "-p:TargetPlatformVersion=$WindowsSdkVersion", '-p:UseBundle=false',
        '-p:WindowsPackageType=None', '-p:AppxPackage=false', '-p:AppxGeneratePriEnabled=false',
        '-p:SkipAppxManifestValidation=true', '-p:AppxGeneratePackageRecipeEnabled=false',
        '-p:EnableCoreMrtTooling=false', '-p:EnableMsixTooling=false', '-p:MsixPackageSupport=false',
        '-p:IncludeCopyLocalFilesOutputGroup=false',
        '-p:WindowsAppSDKSelfContained=true', '-m:3', '-nologo', '-verbosity:minimal')
    $quick = Join-Path $work 'quickjs'
    Invoke-Checked $Cmake @('-S', (Join-Path $repo 'examples/keel/windows-demo/windows/KeelSandboxNative'),
        '-B', $quick, '-G', 'Visual Studio 17 2022', '-A', 'x64', "-DRNW_CXX_DIR=$($rnw.Replace('\','/'))")
    Invoke-Checked $Cmake @('--build', $quick, '--config', 'Release', '--parallel', '4')

    $native = Join-Path $PSScriptRoot 'native'
    foreach ($file in 'Transport.cpp', 'Transport.h', 'ActriumModules.cpp', 'GuestSvgProvider.cpp', 'GuestSvgProvider.h') {
        Copy-Item -LiteralPath (Join-Path $native $file) -Destination "windows/$name/$file" -Force
    }
    Copy-Item -LiteralPath (Join-Path $native 'Helper.cpp') -Destination "windows/$name/$name.cpp" -Force

    [xml] $projectXml = Get-Content -LiteralPath $project
    $xmlNamespace = $projectXml.DocumentElement.NamespaceURI
    $namespace = [Xml.XmlNamespaceManager]::new($projectXml.NameTable)
    $namespace.AddNamespace('msb', $xmlNamespace)
    if (-not $projectXml.SelectSingleNode("//msb:Import[@Project='Actrium.Native.props']", $namespace)) {
        $anchor = $projectXml.SelectSingleNode("//msb:Import[contains(@Project, 'Microsoft.Cpp.targets')]", $namespace)
        $import = $projectXml.CreateElement('Import', $xmlNamespace)
        $import.SetAttribute('Project', 'Actrium.Native.props')
        [void] $projectXml.DocumentElement.InsertBefore($import, $anchor)
        $projectXml.Save((Resolve-Path $project).Path)
    }
    @'
<Project xmlns="http://schemas.microsoft.com/developer/msbuild/2003">
  <ItemGroup>
    <ClCompile Include="Transport.cpp" />
    <ClCompile Include="ActriumModules.cpp" />
    <ClCompile Include="GuestSvgProvider.cpp" />
  </ItemGroup>
  <ItemDefinitionGroup>
    <ClCompile>
      <LanguageStandard>stdcpp20</LanguageStandard>
      <RuntimeLibrary>MultiThreaded</RuntimeLibrary>
      <AdditionalIncludeDirectories>$(ActriumQuickJs);$(ActriumRepo)\packages\keel\native\quickjs\src;$(ActriumRepo)\packages\keel\native\core\src;%(AdditionalIncludeDirectories)</AdditionalIncludeDirectories>
    </ClCompile>
    <Link>
      <AdditionalDependencies>$(ActriumQuickJs)\Release\keel_sandbox.lib;shlwapi.lib;%(AdditionalDependencies)</AdditionalDependencies>
    </Link>
  </ItemDefinitionGroup>
</Project>
'@ | Set-Content -LiteralPath "windows/$name/Actrium.Native.props"
    Invoke-Checked $msbuild ($buildArgs + @("-p:ActriumRepo=$repo", "-p:ActriumQuickJs=$quick"))

    $out = (Resolve-Path 'windows/x64/Release').Path
    $bundles = (New-Item -Path (Join-Path $out 'Bundle') -ItemType Directory -Force).FullName
    Invoke-Checked node @($cli, 'bundle', '--config', (Join-Path $repo 'windows/tests/rnw/metro.config.cjs'),
        '--entry-file', (Join-Path $PSScriptRoot 'Host.tsx'), '--platform', 'windows', '--dev', 'false',
        '--bundle-output', (Join-Path $bundles 'actrium.windows.bundle'), '--assets-dest', $bundles, '--max-workers', '4')
    Write-Output (Join-Path $out "$name.exe")
}
finally {
    Pop-Location
}
