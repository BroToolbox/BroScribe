use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    process::Command,
    sync::OnceLock,
};

/// Returns the compiled, warmed-up `live_timing_worker` executable, compiling
/// it at most once per source revision via `rustc`.
pub fn compiled_live_timing_worker() -> &'static Path {
    static COMPILED: OnceLock<PathBuf> = OnceLock::new();
    COMPILED.get_or_init(|| {
        let program = ensure_compiled();
        // The first launch of a freshly built executable is far slower than
        // later ones (one-time OS checks of the new file); warm it once before
        // any supervisor clock starts.
        let warm = Command::new(&program)
            .arg("warm-up")
            .status()
            .expect("launch live timing fixture");
        assert!(warm.success(), "warm up live timing fixture: {warm}");
        program
    })
}

const COMPILE_FLAGS: &[&str] = &["--edition=2024", "-D", "warnings"];

fn ensure_compiled() -> PathBuf {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let source = manifest_dir.join("tests/fixtures/live_timing_worker.rs");
    let bytes = std::fs::read(&source).expect("read live_timing_worker.rs");
    let mut hash: u64 = 0xcbf29ce484222325;
    let mut mix = |chunk: &[u8]| {
        for &b in chunk {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x100000001b3);
    };
    mix(&bytes);
    mix(std::env::consts::OS.as_bytes());
    mix(std::env::consts::ARCH.as_bytes());
    mix(if cfg!(target_env = "msvc") {
        b"msvc"
    } else {
        b"non-msvc"
    });
    for flag in COMPILE_FLAGS {
        mix(flag.as_bytes());
    }
    let cache_dir = fixture_cache_dir();
    std::fs::create_dir_all(&cache_dir).expect("create live timing fixture cache dir");
    let target = cache_dir.join(format!(
        "live-timing-worker-{hash:016x}{}",
        std::env::consts::EXE_SUFFIX
    ));
    if target.is_file() {
        return target;
    }
    let tmp = cache_dir.join(format!(
        "live-timing-worker-{hash:016x}-{}{}",
        std::process::id(),
        std::env::consts::EXE_SUFFIX
    ));
    compile_live_timing_worker(&tmp);
    match std::fs::rename(&tmp, &target) {
        Ok(()) => {
            remove_msvc_tmp_pdb(&tmp);
            target
        }
        Err(_) if target.is_file() => {
            let _ = std::fs::remove_file(&tmp);
            remove_msvc_tmp_pdb(&tmp);
            target
        }
        Err(_) => tmp,
    }
}

fn remove_msvc_tmp_pdb(tmp: &Path) {
    if !cfg!(target_env = "msvc") {
        return;
    }
    let _ = std::fs::remove_file(tmp.with_extension("pdb"));
    if let Some(stem) = tmp.file_stem().and_then(OsStr::to_str) {
        let underscored = stem.replace('-', "_");
        if underscored != stem {
            let _ = std::fs::remove_file(tmp.with_file_name(format!("{underscored}.pdb")));
        }
    }
}

fn fixture_cache_dir() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        for ancestor in exe.ancestors() {
            if let Some(name) = ancestor.file_name().and_then(OsStr::to_str)
                && matches!(name, "deps" | "build")
                && let Some(profile_dir) = ancestor.parent()
            {
                return profile_dir.join("tmp");
            }
        }
    }
    static FALLBACK_DIR: OnceLock<tempfile::TempDir> = OnceLock::new();
    FALLBACK_DIR
        .get_or_init(|| {
            tempfile::Builder::new()
                .prefix("broscribed-test-fixtures-")
                .tempdir()
                .expect("create fallback live timing fixture cache dir")
        })
        .path()
        .to_path_buf()
}

fn compile_live_timing_worker(program: &Path) {
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let mut compiler = Command::new(rustc);
    compiler
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args(COMPILE_FLAGS)
        .args(["tests/fixtures/live_timing_worker.rs", "-o"]);
    compiler.arg(program);
    if cfg!(target_env = "msvc") {
        // Direct compiler invocations do not inherit Cargo's linker setting.
        // Git for Windows also ships a different executable named link.exe.
        let linker = std::env::var_os("CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("BROSCRIBE_MSVC_BIN").map(|dir| Path::new(&dir).join("link.exe"))
            })
            .or_else(|| {
                std::env::var_os("PATH")
                    .as_deref()
                    .and_then(msvc_linker_on_path)
            });
        if let Some(linker) = linker {
            let mut option = std::ffi::OsString::from("linker=");
            option.push(linker);
            compiler.arg("-C").arg(option);
        }
    }
    let output = compiler
        .output()
        .expect("compile live timing fixture with the required Rust toolchain");
    assert!(
        output.status.success(),
        "compile live timing fixture: {}
{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

pub(crate) fn msvc_linker_on_path(path: &OsStr) -> Option<PathBuf> {
    let tool_dir = std::env::split_paths(path).find(|dir| dir.join("cl.exe").is_file())?;
    let linker = tool_dir.join("link.exe");
    if linker.is_file() {
        std::path::absolute(linker).ok()
    } else {
        None
    }
}
