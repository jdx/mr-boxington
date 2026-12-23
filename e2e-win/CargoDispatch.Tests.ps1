Describe 'Cargo command dispatch' {
    BeforeAll {
        # Release builds ignore MBX_TEST_SHIM_DIR, so their `mbx setup` would
        # replace the developer's own Cargo shim. `--status` writes nothing and
        # names the shim setup would use, so call this before any setup.
        function Assert-IsolatedSetup {
            $status = & mbx setup --status 2>&1 | Out-String
            # Match only the ASCII tail: PowerShell can misdecode a profile path
            # with non-ASCII characters in the output of a native command.
            $expected = Join-Path (Split-Path -Leaf $script:TestRoot) 'mbx\bin\cargo.exe'
            if (-not $status.Contains($expected)) {
                throw "this test needs a debug build of mbx, but the one on PATH would run ``mbx setup`` on your real profile: $($status.Trim())"
            }
        }
    }

    BeforeEach {
        $script:OriginalDir = Get-Location
        $script:OriginalCacheDir = [Environment]::GetEnvironmentVariable('MBX_CACHE_DIR', 'Process')
        $script:OriginalGcAuto = [Environment]::GetEnvironmentVariable('MBX_GC_AUTO', 'Process')
        $script:OriginalTargetDir = [Environment]::GetEnvironmentVariable('CARGO_TARGET_DIR', 'Process')
        $script:OriginalShimDir = [Environment]::GetEnvironmentVariable('MBX_TEST_SHIM_DIR', 'Process')
        $script:OriginalRustAnalyzerConfig = [Environment]::GetEnvironmentVariable('MBX_TEST_RUST_ANALYZER_CONFIG', 'Process')
        $script:OriginalMiseShell = [Environment]::GetEnvironmentVariable('MISE_SHELL', 'Process')
        $script:OriginalMiseConfigFile = [Environment]::GetEnvironmentVariable('MISE_CONFIG_FILE', 'Process')
        $script:TestRoot = Join-Path $TestDrive ([System.Guid]::NewGuid().ToString())
        New-Item -ItemType Directory -Path $script:TestRoot | Out-Null
        Set-Location $script:TestRoot
        $env:MBX_CACHE_DIR = Join-Path $script:TestRoot 'cache'
        $env:MBX_GC_AUTO = '0'
        Remove-Item Env:CARGO_TARGET_DIR -ErrorAction Ignore
        # Windows finds LocalAppData and AppData without reading the
        # environment, so `mbx setup` would otherwise write the shim and the
        # rust-analyzer config into the real profile. Debug builds take both
        # locations from these variables instead.
        $env:MBX_TEST_SHIM_DIR = Join-Path $script:TestRoot 'mbx\bin'
        $env:MBX_TEST_RUST_ANALYZER_CONFIG = Join-Path $script:TestRoot 'config\rust-analyzer\rust-analyzer.toml'
        # In a shell with mise activated, `mbx setup --status` would check the
        # developer's mise config. The Bats suite clears these for the same reason.
        Remove-Item Env:MISE_SHELL -ErrorAction Ignore
        Remove-Item Env:MISE_CONFIG_FILE -ErrorAction Ignore
    }

    AfterEach {
        Set-Location $script:OriginalDir
        foreach ($item in @(
            @{ Name = 'MBX_CACHE_DIR'; Value = $script:OriginalCacheDir },
            @{ Name = 'MBX_GC_AUTO'; Value = $script:OriginalGcAuto },
            @{ Name = 'CARGO_TARGET_DIR'; Value = $script:OriginalTargetDir },
            @{ Name = 'MBX_TEST_SHIM_DIR'; Value = $script:OriginalShimDir },
            @{ Name = 'MBX_TEST_RUST_ANALYZER_CONFIG'; Value = $script:OriginalRustAnalyzerConfig },
            @{ Name = 'MISE_SHELL'; Value = $script:OriginalMiseShell },
            @{ Name = 'MISE_CONFIG_FILE'; Value = $script:OriginalMiseConfigFile }
        )) {
            if ($null -eq $item.Value) {
                Remove-Item "Env:$($item.Name)" -ErrorAction Ignore
            } else {
                [Environment]::SetEnvironmentVariable($item.Name, $item.Value, 'Process')
            }
        }
    }

    It 'forwards cargo new' {
        $output = & mbx new --vcs none new-project 2>&1 | Out-String
        $status = $LASTEXITCODE

        $status | Should -Be 0 -Because $output
        Test-Path -LiteralPath 'new-project\Cargo.toml' | Should -BeTrue
    }

    It 'forwards cargo init' {
        New-Item -ItemType Directory -Path initialized-project | Out-Null
        Set-Location initialized-project

        $output = & mbx init --vcs none 2>&1 | Out-String
        $status = $LASTEXITCODE

        $status | Should -Be 0 -Because $output
        Test-Path -LiteralPath 'Cargo.toml' | Should -BeTrue
    }

    It 'forwards cargo aliases that mbx does not know' {
        New-Item -ItemType Directory -Path .cargo | Out-Null
        @"
[alias]
mbx-probe = "new --vcs none"
"@ | Set-Content -Encoding utf8 .cargo\config.toml

        $output = & mbx mbx-probe alias-project 2>&1 | Out-String
        $status = $LASTEXITCODE

        $status | Should -Be 0 -Because $output
        Test-Path -LiteralPath 'alias-project\Cargo.toml' | Should -BeTrue
    }

    It 'lets cargo reject an unknown command' {
        $output = & mbx command-added-after-mbx --future-flag value 2>&1 | Out-String
        $status = $LASTEXITCODE

        $status | Should -Not -Be 0
        $output | Should -Match 'no such command: .*command-added-after-mbx'
    }

    It 'installs and dispatches the cargo.exe shim' {
        Assert-IsolatedSetup
        $mbx = (Get-Command mbx).Source
        $originalPath = $env:PATH
        $originalDisable = $env:MBX_DISABLE
        $shimDir = $env:MBX_TEST_SHIM_DIR
        $targetFile = Join-Path $shimDir 'mbx-target'
        try {
            $output = & $mbx setup 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $output

            Test-Path -LiteralPath (Join-Path $shimDir 'cargo.exe') | Should -BeTrue
            Test-Path -LiteralPath $targetFile | Should -BeTrue
            Test-Path -LiteralPath $env:MBX_TEST_RUST_ANALYZER_CONFIG | Should -BeTrue
            $statusOutput = & $mbx setup --status 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $statusOutput

            # A versioned installer may remove the exact binary setup recorded.
            # The shim and status checks should then follow the active mbx on PATH.
            $missingTarget = Join-Path $shimDir 'removed-version\mbx.exe'
            $targetBytes = [Text.Encoding]::Unicode.GetBytes($missingTarget)
            [IO.File]::WriteAllBytes($targetFile, $targetBytes)
            $mbxDir = Split-Path -Parent $mbx
            $env:PATH = "$mbxDir;$originalPath"
            $statusOutput = & $mbx setup --status 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $statusOutput

            $env:PATH = "$shimDir;$mbxDir;$originalPath"
            $env:MBX_DISABLE = '1'
            $version = & cargo.exe --version 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $version
            $version | Should -Match '^cargo '
        } finally {
            $env:PATH = $originalPath
            if ($null -eq $originalDisable) {
                Remove-Item Env:MBX_DISABLE -ErrorAction Ignore
            } else {
                $env:MBX_DISABLE = $originalDisable
            }
        }
    }

    It 'skips the mise mbx shim when the cargo.exe shim forwards' {
        Assert-IsolatedSetup
        $mbx = (Get-Command mbx).Source
        $originalPath = $env:PATH
        $originalDisable = $env:MBX_DISABLE
        $shimDir = $env:MBX_TEST_SHIM_DIR
        try {
            $output = & $mbx setup 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $output

            # Outside a directory whose mise config enables mbx, mise's shim
            # fails. Any executable that is not mbx stands in for it here.
            $miseShims = Join-Path $script:TestRoot 'mise\shims'
            New-Item -ItemType Directory -Path $miseShims | Out-Null
            Copy-Item -LiteralPath (Join-Path $env:SystemRoot 'System32\whoami.exe') -Destination (Join-Path $miseShims 'mbx.exe')

            $env:PATH = "$shimDir;$miseShims;$originalPath"
            $env:MBX_DISABLE = '1'
            $version = & cargo.exe --version 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $version
            $version | Should -Match '^cargo '
        } finally {
            $env:PATH = $originalPath
            if ($null -eq $originalDisable) {
                Remove-Item Env:MBX_DISABLE -ErrorAction Ignore
            } else {
                $env:MBX_DISABLE = $originalDisable
            }
        }
    }
}
