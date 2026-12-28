Describe 'Rust compilation cache' {
    BeforeEach {
        $script:OriginalDir = Get-Location
        $script:OriginalCacheDir = [Environment]::GetEnvironmentVariable('MBX_CACHE_DIR', 'Process')
        $script:OriginalGcAuto = [Environment]::GetEnvironmentVariable('MBX_GC_AUTO', 'Process')
        $script:OriginalTargetViews = [Environment]::GetEnvironmentVariable('MBX_TARGET_VIEWS', 'Process')
        $script:OriginalTargetDir = [Environment]::GetEnvironmentVariable('CARGO_TARGET_DIR', 'Process')
        $script:TestRoot = Join-Path $TestDrive ([System.Guid]::NewGuid().ToString())
        New-Item -ItemType Directory -Path $script:TestRoot | Out-Null
        Set-Location $script:TestRoot
        $env:MBX_CACHE_DIR = Join-Path $script:TestRoot 'cache'
        $env:MBX_GC_AUTO = '0'
        $env:MBX_TARGET_VIEWS = '0'
        Remove-Item Env:CARGO_TARGET_DIR -ErrorAction Ignore
    }

    AfterEach {
        Set-Location $script:OriginalDir
        foreach ($item in @(
            @{ Name = 'MBX_CACHE_DIR'; Value = $script:OriginalCacheDir },
            @{ Name = 'MBX_GC_AUTO'; Value = $script:OriginalGcAuto },
            @{ Name = 'MBX_TARGET_VIEWS'; Value = $script:OriginalTargetViews },
            @{ Name = 'CARGO_TARGET_DIR'; Value = $script:OriginalTargetDir }
        )) {
            if ($null -eq $item.Value) {
                Remove-Item "Env:$($item.Name)" -ErrorAction Ignore
            } else {
                [Environment]::SetEnvironmentVariable($item.Name, $item.Value, 'Process')
            }
        }
    }

    It 'caches a library with a native search path' {
        New-Item -ItemType Directory -Path src | Out-Null
        @'
[package]
name = "native-search-fixture"
version = "0.1.0"
edition = "2024"
'@ | Set-Content -Encoding utf8 Cargo.toml
        @'
fn main() {
    println!("cargo:rustc-link-search=native={}", std::env::var("OUT_DIR").unwrap());
}
'@ | Set-Content -Encoding utf8 build.rs
        'pub fn value() -> u8 { 1 }' | Set-Content -Encoding utf8 src\lib.rs

        $lockfile = & cargo generate-lockfile 2>&1 | Out-String
        $LASTEXITCODE | Should -Be 0 -Because $lockfile

        $cold = & mbx build 2>&1 | Out-String
        $LASTEXITCODE | Should -Be 0 -Because $cold
        $cold | Should -Match 'stored locally'

        Remove-Item -Recurse -Force target
        $warm = & mbx build 2>&1 | Out-String
        $LASTEXITCODE | Should -Be 0 -Because $warm
        $warm | Should -Match 'mbx\[cache\]: (?:object cache: )?[1-9][0-9]* hits'
    }

    # `{:?}` doubles every Windows separator, so a search for the path as
    # written called this output portable and handed one checkout another's.
    It 'reruns a build script that embeds an escaped checkout path, shared root <Share>' -ForEach @(
        @{ Share = '0' }
        @{ Share = '1' }
    ) {
        New-Item -ItemType Directory -Path A\src, A\data | Out-Null
        @'
[package]
name = "escaped-path-fixture"
version = "0.1.0"
edition = "2024"
'@ | Set-Content -Encoding utf8 A\Cargo.toml
        @'
fn main() {
    let manifest = std::env::var_os("CARGO_MANIFEST_DIR").unwrap();
    let data = std::path::Path::new(&manifest).join("data").join("msg.txt");
    println!("cargo:rerun-if-changed={}", data.display());
    let generated = format!("pub static MSG: &str = include_str!({:?});", data.to_str().unwrap());
    let out_dir = std::env::var_os("OUT_DIR").unwrap();
    std::fs::write(std::path::Path::new(&out_dir).join("gen.rs"), generated).unwrap();
}
'@ | Set-Content -Encoding utf8 A\build.rs
        'include!(concat!(env!("OUT_DIR"), "/gen.rs")); fn main() { print!("{}", MSG); }' |
            Set-Content -Encoding utf8 A\src\main.rs
        'original' | Set-Content -NoNewline A\data\msg.txt

        $originalShare = [Environment]::GetEnvironmentVariable('MBX_SHARE_WORKSPACE_ROOT', 'Process')
        $env:MBX_SHARE_WORKSPACE_ROOT = $Share
        try {
            Set-Location A
            $lockfile = & cargo generate-lockfile 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $lockfile
            Set-Location ..
            Copy-Item -Recurse A B

            Set-Location A
            $first = & mbx build 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $first
            Set-Location ..

            # A's copy now differs, and B's source changes so that its crate
            # compiles rather than restoring A's binary.
            'edited' | Set-Content -NoNewline A\data\msg.txt
            Add-Content B\src\main.rs '// second checkout'
            Set-Location B
            $second = & mbx build 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $second
            (& target\debug\escaped-path-fixture.exe) | Should -Be 'original' -Because $second
        } finally {
            if ($null -eq $originalShare) {
                Remove-Item Env:MBX_SHARE_WORKSPACE_ROOT -ErrorAction Ignore
            } else {
                $env:MBX_SHARE_WORKSPACE_ROOT = $originalShare
            }
        }
    }

    # Cargo names the checkout through the junction, so the resolved path is a
    # spelling that no placeholder replaces.
    It 'does not share a build script that prints the path behind a junction' {
        New-Item -ItemType Directory -Path real-a\src | Out-Null
        @'
[package]
name = "junction-path-fixture"
version = "0.1.0"
edition = "2024"
'@ | Set-Content -Encoding utf8 real-a\Cargo.toml
        @'
fn main() {
    let manifest = std::env::var_os("CARGO_MANIFEST_DIR").unwrap();
    let resolved = std::fs::canonicalize(manifest).unwrap();
    let resolved = resolved.to_str().unwrap().trim_start_matches(r"\\?\");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rustc-env=BUILT_IN={resolved}");
}
'@ | Set-Content -Encoding utf8 real-a\build.rs
        'fn main() { print!("{}", env!("BUILT_IN")); }' | Set-Content -Encoding utf8 real-a\src\main.rs

        Set-Location real-a
        $lockfile = & cargo generate-lockfile 2>&1 | Out-String
        $LASTEXITCODE | Should -Be 0 -Because $lockfile
        Set-Location ..
        Copy-Item -Recurse real-a real-b
        New-Item -ItemType Junction -Path A -Target (Join-Path $PWD real-a) | Out-Null
        New-Item -ItemType Junction -Path B -Target (Join-Path $PWD real-b) | Out-Null

        Set-Location A
        $first = & mbx build 2>&1 | Out-String
        $LASTEXITCODE | Should -Be 0 -Because $first
        Set-Location ..

        Add-Content B\src\main.rs '// second checkout'
        Set-Location B
        $second = & mbx build 2>&1 | Out-String
        $LASTEXITCODE | Should -Be 0 -Because $second
        (& target\debug\junction-path-fixture.exe) | Should -BeLike '*real-b' -Because $second
    }

    # aws-lc-sys prints its OUT_DIR by its 8.3 short name. Restored as written,
    # that would name the checkout that ran the script.
    It 'restores a printed short name as the receiving checkout''s own' {
        New-Item -ItemType Directory -Path short-name-checkout-a\src | Out-Null
        $fso = New-Object -ComObject Scripting.FileSystemObject
        if ($fso.GetFolder((Join-Path $PWD short-name-checkout-a)).ShortPath -notmatch 'SHORT-~') {
            Set-ItResult -Skipped -Because 'this volume keeps no 8.3 short names'
            return
        }
        @'
[package]
name = "short-name-fixture"
version = "0.1.0"
edition = "2024"
'@ | Set-Content -Encoding utf8 short-name-checkout-a\Cargo.toml
        @'
use std::io::Write as _;
use std::os::windows::ffi::{OsStrExt as _, OsStringExt as _};

unsafe extern "system" {
    fn GetShortPathNameW(long: *const u16, short: *mut u16, size: u32) -> u32;
}

fn main() {
    let out_dir = std::env::var_os("OUT_DIR").unwrap();
    std::fs::write(std::path::Path::new(&out_dir).join("marker.txt"), "generated").unwrap();
    let wide: Vec<u16> = out_dir.encode_wide().chain([0]).collect();
    let mut short = vec![0u16; 1024];
    let length = unsafe { GetShortPathNameW(wide.as_ptr(), short.as_mut_ptr(), 1024) };
    let short = std::ffi::OsString::from_wide(&short[..length as usize]);
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rustc-env=SHORT_OUT_DIR={}", short.to_str().unwrap());
    let runs = std::env::var_os("SHORT_NAME_FIXTURE_RUNS").unwrap();
    let mut runs = std::fs::OpenOptions::new().create(true).append(true).open(runs).unwrap();
    writeln!(runs, "ran").unwrap();
}
'@ | Set-Content -Encoding utf8 short-name-checkout-a\build.rs
        @'
fn main() {
    let marker = std::path::Path::new(env!("SHORT_OUT_DIR")).join("marker.txt");
    print!("{} {}", env!("SHORT_OUT_DIR"), std::fs::read_to_string(marker).unwrap());
}
'@ | Set-Content -Encoding utf8 short-name-checkout-a\src\main.rs

        $env:SHORT_NAME_FIXTURE_RUNS = Join-Path $PWD runs.txt
        try {
            Set-Location short-name-checkout-a
            $lockfile = & cargo generate-lockfile 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $lockfile
            Set-Location ..
            Copy-Item -Recurse short-name-checkout-a short-name-checkout-b

            Set-Location short-name-checkout-a
            $first = & mbx build 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $first
            (& target\debug\short-name-fixture.exe) | Should -BeLike '*SHORT-~1*generated' -Because $first
            Set-Location ..
            Remove-Item -Recurse -Force short-name-checkout-a

            Set-Location short-name-checkout-b
            $second = & mbx build 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $second
            (& target\debug\short-name-fixture.exe) | Should -BeLike '*SHORT-~2*generated' -Because $second
            # The script itself was restored rather than run again.
            @(Get-Content $env:SHORT_NAME_FIXTURE_RUNS).Count | Should -Be 1 -Because $second
        } finally {
            Remove-Item Env:SHORT_NAME_FIXTURE_RUNS -ErrorAction Ignore
        }
    }

    It 'restores a natively linked executable' {
        New-Item -ItemType Directory -Path src | Out-Null
        @'
[package]
name = "native-link-fixture"
version = "0.1.0"
edition = "2024"
'@ | Set-Content -Encoding utf8 Cargo.toml
        'fn main() { println!("linked"); }' | Set-Content -Encoding utf8 src\main.rs

        $lockfile = & cargo generate-lockfile 2>&1 | Out-String
        $LASTEXITCODE | Should -Be 0 -Because $lockfile
        $cold = & mbx build --release 2>&1 | Out-String
        $LASTEXITCODE | Should -Be 0 -Because $cold

        Remove-Item -Recurse -Force target
        $warm = & mbx build --release 2>&1 | Out-String
        $LASTEXITCODE | Should -Be 0 -Because $warm
        $warm | Should -Match 'mbx\[cache\]: (?:object cache: )?[1-9][0-9]* hits'
        Test-Path target\release\native-link-fixture.exe | Should -BeTrue
    }

    # A stack size in RUSTFLAGS reaches every proc macro, build script, and
    # binary, and used to bypass all of them. A MSVC link is not reproducible,
    # so each fresh proc-macro DLL then hashed differently and every crate
    # compiled against it missed as well.
    It 'restores proc macros and build scripts linked with a stack size' {
        New-Item -ItemType Directory -Path src, macros\src | Out-Null
        @'
[package]
name = "stack-fixture"
version = "0.1.0"
edition = "2024"

[dependencies]
stack-macros = { path = "macros" }
'@ | Set-Content -Encoding utf8 Cargo.toml
        @'
[package]
name = "stack-macros"
version = "0.1.0"
edition = "2024"

[lib]
proc-macro = true
'@ | Set-Content -Encoding utf8 macros\Cargo.toml
        @'
use proc_macro::TokenStream;

#[proc_macro]
pub fn answer(_: TokenStream) -> TokenStream {
    "42u8".parse().unwrap()
}
'@ | Set-Content -Encoding utf8 macros\src\lib.rs
        'fn main() { println!("cargo:rerun-if-changed=build.rs"); }' | Set-Content -Encoding utf8 build.rs
        'fn main() { println!("{}", stack_macros::answer!()); }' | Set-Content -Encoding utf8 src\main.rs

        $original = [Environment]::GetEnvironmentVariable('RUSTFLAGS', 'Process')
        $env:RUSTFLAGS = '-C link-arg=/STACK:8000000'
        try {
            $lockfile = & cargo generate-lockfile 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $lockfile
            $cold = & mbx build 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $cold

            Remove-Item -Recurse -Force target
            $warm = & mbx build 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $warm
            # Both the proc-macro DLL and the build script restore, so
            # nothing is left to compile and nothing bypasses.
            $warm | Should -Match 'mbx\[cache\]: (?:object cache: )?[1-9][0-9]* hits, 0 misses' -Because $warm
            $warm | Should -Not -Match '[1-9][0-9]* bypassed' -Because $warm
            $run = & target\debug\stack-fixture.exe 2>&1 | Out-String
            $run.Trim() | Should -Be '42'
        } finally {
            [Environment]::SetEnvironmentVariable('RUSTFLAGS', $original, 'Process')
        }
    }

    # Windows scans a new executable before its first run, and the cost
    # follows its size, so what mbx leaves at a build script's path has to be
    # small. It starts the mbx pinned under the profile, and the build script
    # itself when that mbx is gone.
    It 'runs a build script through a small launcher' {
        New-Item -ItemType Directory -Path src | Out-Null
        @'
[package]
name = "launcher-fixture"
version = "0.1.0"
edition = "2024"
'@ | Set-Content -Encoding utf8 Cargo.toml
        @'
fn main() {
    println!("cargo:rerun-if-env-changed=LAUNCHER_FIXTURE");
    let value = std::env::var("LAUNCHER_FIXTURE").unwrap_or_default();
    println!("cargo:rustc-env=LAUNCHER_FIXTURE={value}");
}
'@ | Set-Content -Encoding utf8 build.rs
        'fn main() { println!("{}", env!("LAUNCHER_FIXTURE")); }' | Set-Content -Encoding utf8 src\main.rs

        $original = [Environment]::GetEnvironmentVariable('LAUNCHER_FIXTURE', 'Process')
        try {
            $env:LAUNCHER_FIXTURE = 'one'
            $lockfile = & cargo generate-lockfile 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $lockfile
            $cold = & mbx build 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $cold
            (& target\debug\launcher-fixture.exe | Out-String).Trim() | Should -Be 'one'

            $preserved = @(Get-ChildItem -Recurse -File target\debug\build | Where-Object { $_.Name.EndsWith('.mbx-real') })
            $preserved.Count | Should -Be 1
            $launcher = Get-Item -LiteralPath ($preserved[0].FullName -replace '\.mbx-real$', '')
            $launcher.Length | Should -BeLessThan 1MB
            $pinned = @(Get-ChildItem -File target\debug\.mbx-build-script-shims\*\mbx.exe)
            $pinned.Count | Should -Be 1

            # Plain Cargo reruns the script through the launcher and the
            # pinned mbx, which runs it uncached outside a session.
            $env:LAUNCHER_FIXTURE = 'two'
            $plain = & cargo build 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $plain
            (& target\debug\launcher-fixture.exe | Out-String).Trim() | Should -Be 'two'

            # Without the pinned mbx the launcher runs the build script itself.
            Remove-Item -Recurse -Force target\debug\.mbx-build-script-shims
            $env:LAUNCHER_FIXTURE = 'three'
            $alone = & cargo build 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $alone
            (& target\debug\launcher-fixture.exe | Out-String).Trim() | Should -Be 'three'
            (Get-Item -LiteralPath $launcher.FullName).Length | Should -Be $launcher.Length

            # A fresh target directory gets its launcher from a cache hit.
            Remove-Item -Recurse -Force target
            $env:LAUNCHER_FIXTURE = 'one'
            $warm = & mbx build 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $warm
            $warm | Should -Match 'mbx\[cache\]: (?:object cache: )?[1-9][0-9]* hits, 0 misses' -Because $warm
            (& target\debug\launcher-fixture.exe | Out-String).Trim() | Should -Be 'one'
        } finally {
            [Environment]::SetEnvironmentVariable('LAUNCHER_FIXTURE', $original, 'Process')
        }
    }

    It 'restores an MSVC object compiled through mbx exec' {
        New-Item -ItemType Directory -Path src | Out-Null
        'int answer(void) { return 42; }' | Set-Content -Encoding ascii src\hello.c

        $cold = & mbx exec cl.exe /nologo /Z7 /Brepro /Fohello.obj /c src\hello.c 2>&1 | Out-String
        $LASTEXITCODE | Should -Be 0 -Because $cold
        Test-Path hello.obj | Should -BeTrue

        Remove-Item hello.obj
        $warm = & mbx exec cl.exe /nologo /Z7 /Brepro /Fohello.obj /c src\hello.c 2>&1 | Out-String
        $LASTEXITCODE | Should -Be 0 -Because $warm
        $warm | Should -Match 'mbx\[cache\]: (?:object cache: )?1 hits'
        Test-Path hello.obj | Should -BeTrue
    }

    It 'notices a header behind a junction in INCLUDE and compiles in turn when there are too many' {
        New-Item -ItemType Directory -Path src, first, late\sub, elsewhere | Out-Null
        New-Item -ItemType Junction -Path first\sub -Target (Join-Path $PWD 'elsewhere') | Out-Null
        "#include <sub/value.h>`nint main(void) { return VALUE; }" | Set-Content -Encoding ascii src\value.c
        '#define VALUE 7' | Set-Content -Encoding ascii late\sub\value.h
        $include = $env:INCLUDE
        $report = Join-Path $PWD 'report.json'
        $env:INCLUDE = "$PWD\first;$PWD\late;$include"
        $env:MBX_STATS_REPORT = $report
        function Build([int]$Hits, [int]$Unconsulted, [int]$Value) {
            Remove-Item value.obj, value.exe -ErrorAction Ignore
            $output = & mbx exec cl.exe /nologo /Z7 /Brepro /Fovalue.obj /c src\value.c 2>&1 | Out-String
            $LASTEXITCODE | Should -Be 0 -Because $output
            $text = Get-Content -Raw $report
            $text | Should -Match "`"hits`"\s*:\s*$Hits\b" -Because $output
            $text | Should -Match "`"unconsulted`"\s*:\s*$Unconsulted\b" -Because $output
            & link.exe /nologo /OUT:value.exe value.obj | Out-Null
            & .\value.exe
            $LASTEXITCODE | Should -Be $Value
        }
        try {
            Build 0 1 7
            Build 1 0 7
            '#define VALUE 9' | Set-Content -Encoding ascii elsewhere\value.h
            Build 0 0 9
            Build 1 0 9

            # Over the limit nothing is stored, but the compile still takes a
            # permit from the scheduler.
            $decisions = Join-Path $env:MBX_CACHE_DIR 'scheduler\decisions.jsonl'
            $admitted = { @(Select-String -Path $decisions -Pattern '"event":"admitted"').Count }
            $before = & $admitted
            foreach ($number in 1..16384) {
                [IO.File]::Create("$PWD\elsewhere\$number.h").Dispose()
            }
            Build 0 1 9
            Build 0 1 9
            & $admitted | Should -Be ($before + 2)
        } finally {
            $env:INCLUDE = $include
            Remove-Item Env:MBX_STATS_REPORT
        }
    }
}
