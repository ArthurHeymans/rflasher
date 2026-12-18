use std::env;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use clap::Subcommand;

const WORKSPACE_TEST_FEATURES: &str =
    "rflasher/linux-gpio,rflasher/ati-spi,rflasher/repl,rflasher/gen-tools";
const FIRMWARE_MANIFEST: &str = "crates/rflasher-chips-codegen/tests/firmware/Cargo.toml";
const PANIC_FREE_MANIFEST: &str = "validation/panic-free/Cargo.toml";

const PANIC_SYMBOL_MARKERS: &[&str] = &[
    "rust_begin_unwind",
    "panic_is_possible",
    "panicking",
    "panic_fmt",
    "panic_bounds_check",
    "unwrap_failed",
    "expect_failed",
    "slice_index_fail",
    "len_mismatch_fail",
    "handle_alloc_error",
];

#[derive(Subcommand, Clone, Copy, Debug)]
pub enum VerifyTarget {
    /// Check rustfmt formatting across the workspace
    Fmt,
    /// Run clippy across host, portable, and no_std targets
    Clippy,
    /// Run workspace and standalone firmware tests
    Test,
    /// Check and test no_std / no_alloc crates
    NoStd,
    /// Link the freestanding panic-free audit binary and check for panic symbols
    PanicFree,
    /// Clippy and build the WASM web frontend
    Wasm,
    /// Package the workspace and validate the packaged chip database
    Package,
    /// Run Miri on pure-Rust and unsafe-bearing crates (requires nightly + miri)
    Miri,
    /// Compare production Intel and AMD drivers against femu.
    Femu,
    /// Check all generated chip profiles and boundary erase plans.
    Catalog,
    /// Run smart-write, protection and parser properties.
    Properties,
    /// Run historical regression checks, including femu.
    Regression,
    /// Prove bulk address arithmetic (requires cargo-kani).
    Kani,
    /// Fast local loop: fmt + clippy + test
    Fast,
    /// Full verification: fast + femu + no-std + wasm + package + miri
    Full,
}

pub fn run(target: VerifyTarget) -> Result<(), String> {
    let root = workspace_root()?;
    match target {
        VerifyTarget::Fmt => run_fmt(&root),
        VerifyTarget::Clippy => run_clippy(&root),
        VerifyTarget::Test => run_tests(&root),
        VerifyTarget::NoStd => run_no_std(&root),
        VerifyTarget::PanicFree => run_panic_free(&root),
        VerifyTarget::Wasm => run_wasm(&root),
        VerifyTarget::Package => run_package(&root),
        VerifyTarget::Miri => run_miri(&root),
        VerifyTarget::Femu => run_femu(&root),
        VerifyTarget::Catalog => run_catalog(&root),
        VerifyTarget::Properties => run_properties(&root),
        VerifyTarget::Regression => {
            run_catalog(&root)?;
            run_properties(&root)?;
            run_cmd(
                &root,
                &cargo(),
                [
                    "test",
                    "-p",
                    "rflasher-core",
                    "--features",
                    "std",
                    "--lib",
                    "layout::",
                ],
                &[],
            )?;
            run_femu(&root)
        }
        VerifyTarget::Kani => run_cmd(&root.join("validation"), &cargo(), ["kani"], &[]),
        VerifyTarget::Fast => {
            run_fmt(&root)?;
            run_clippy(&root)?;
            run_tests(&root)
        }
        VerifyTarget::Full => {
            run_fmt(&root)?;
            run_clippy(&root)?;
            run_tests(&root)?;
            run_femu(&root)?;
            run_no_std(&root)?;
            run_wasm(&root)?;
            run_package(&root)?;
            run_miri(&root)
        }
    }
}

fn workspace_root() -> Result<PathBuf, String> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| "xtask manifest has no parent directory".to_string())
}

fn cargo() -> String {
    env::var("CARGO").unwrap_or_else(|_| "cargo".to_string())
}

fn run_cmd<I, S>(cwd: &Path, program: &str, args: I, envs: &[(&str, &str)]) -> Result<(), String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let args_vec: Vec<String> = args
        .into_iter()
        .map(|a| a.as_ref().to_string_lossy().into_owned())
        .collect();
    eprintln!("==> {} {}", program, args_vec.join(" "));

    let mut cmd = Command::new(program);
    cmd.current_dir(cwd).args(&args_vec);
    for &(k, v) in envs {
        cmd.env(k, v);
    }

    let status = cmd
        .status()
        .map_err(|e| format!("failed to run `{program}`: {e}"))?;
    if !status.success() {
        return Err(format!(
            "command failed ({status}): {} {}",
            program,
            args_vec.join(" ")
        ));
    }
    Ok(())
}

fn run_fmt(root: &Path) -> Result<(), String> {
    let cargo_bin = cargo();
    run_cmd(root, &cargo_bin, ["fmt", "--all", "--", "--check"], &[])?;
    run_cmd(
        root,
        &cargo_bin,
        [
            "fmt",
            "--manifest-path",
            PANIC_FREE_MANIFEST,
            "--",
            "--check",
        ],
        &[],
    )
}

fn run_clippy(root: &Path) -> Result<(), String> {
    let cargo_bin = cargo();
    run_cmd(
        root,
        &cargo_bin,
        [
            "clippy",
            "--workspace",
            "--exclude",
            "rflasher-wasm",
            "--all-targets",
            "--features",
            WORKSPACE_TEST_FEATURES,
            "--",
            "-D",
            "warnings",
        ],
        &[],
    )?;
    run_cmd(
        root,
        &cargo_bin,
        [
            "clippy",
            "-p",
            "rflasher",
            "--no-default-features",
            "--features",
            "portable-programmers",
            "--all-targets",
            "--",
            "-D",
            "warnings",
        ],
        &[],
    )?;
    run_cmd(
        root,
        &cargo_bin,
        [
            "clippy",
            "-p",
            "rflasher-chip-types",
            "-p",
            "rflasher-pci",
            "-p",
            "rflasher-core",
            "-p",
            "rflasher-internal",
            "--no-default-features",
            "--lib",
            "--",
            "-D",
            "clippy::panic",
            "-D",
            "clippy::unwrap_used",
            "-D",
            "clippy::expect_used",
            "-D",
            "clippy::indexing_slicing",
            "-D",
            "clippy::unreachable",
            "-D",
            "clippy::todo",
            "-D",
            "clippy::unimplemented",
            "-D",
            "warnings",
        ],
        &[],
    )
}

fn run_femu(root: &Path) -> Result<(), String> {
    let dir = root.join("validation");
    let cargo = cargo();
    run_cmd(&dir, &cargo, ["fmt", "--", "--check"], &[])?;
    run_cmd(
        &dir,
        &cargo,
        ["clippy", "--locked", "--all-targets", "--", "-Dwarnings"],
        &[],
    )?;
    run_cmd(&dir, &cargo, ["test", "--locked"], &[])?;
    if std::env::var_os("RFLASHER_ROMS").is_some() {
        run_cmd(
            &dir,
            &cargo,
            [
                "test",
                "--locked",
                "--test",
                "controllers",
                "local_firmware_images",
                "--",
                "--ignored",
            ],
            &[],
        )?;
    }
    Ok(())
}

fn run_catalog(root: &Path) -> Result<(), String> {
    run_cmd(
        root,
        &cargo(),
        [
            "test",
            "-p",
            "rflasher-chip-defs",
            "-p",
            "rflasher-chips-codegen",
            "-p",
            "rflasher-chips",
            "--features",
            "static-chips",
        ],
        &[],
    )?;
    run_cmd(
        root,
        &cargo(),
        [
            "test",
            "-p",
            "rflasher-core",
            "--features",
            "std",
            "--lib",
            "catalog_addressing",
        ],
        &[],
    )
}

fn run_properties(root: &Path) -> Result<(), String> {
    run_cmd(
        root,
        &cargo(),
        [
            "test",
            "-p",
            "rflasher-core",
            "--features",
            "std",
            "--test",
            "properties",
        ],
        &[],
    )
}

fn run_tests(root: &Path) -> Result<(), String> {
    let cargo_bin = cargo();
    run_cmd(
        root,
        &cargo_bin,
        [
            "test",
            "--workspace",
            "--exclude",
            "rflasher-wasm",
            "--features",
            WORKSPACE_TEST_FEATURES,
        ],
        &[],
    )?;
    run_firmware_tests(root)
}

fn run_firmware_tests(root: &Path) -> Result<(), String> {
    let cargo_bin = cargo();
    run_cmd(
        root,
        &cargo_bin,
        ["test", "--manifest-path", FIRMWARE_MANIFEST],
        &[],
    )?;
    run_cmd(
        root,
        &cargo_bin,
        [
            "test",
            "--manifest-path",
            FIRMWARE_MANIFEST,
            "--features",
            "alloc",
        ],
        &[],
    )
}

fn run_no_std(root: &Path) -> Result<(), String> {
    let cargo_bin = cargo();
    let checks: &[&[&str]] = &[
        &[
            "check",
            "-p",
            "rflasher-chip-types",
            "--no-default-features",
            "--target",
            "x86_64-unknown-none",
        ],
        &[
            "check",
            "-p",
            "rflasher-chip-types",
            "--no-default-features",
            "--features",
            "alloc",
            "--target",
            "x86_64-unknown-none",
        ],
        &[
            "check",
            "-p",
            "rflasher-core",
            "--no-default-features",
            "--target",
            "x86_64-unknown-none",
        ],
        &[
            "check",
            "-p",
            "rflasher-core",
            "--no-default-features",
            "--features",
            "alloc",
            "--target",
            "x86_64-unknown-none",
        ],
        &[
            "check",
            "-p",
            "rflasher-internal",
            "--no-default-features",
            "--target",
            "x86_64-unknown-none",
        ],
        &[
            "check",
            "--manifest-path",
            FIRMWARE_MANIFEST,
            "--target",
            "x86_64-unknown-none",
        ],
        &[
            "check",
            "--manifest-path",
            FIRMWARE_MANIFEST,
            "--target",
            "x86_64-unknown-none",
            "--features",
            "alloc",
        ],
    ];

    for args in checks {
        run_cmd(root, &cargo_bin, *args, &[])?;
    }
    run_panic_free(root)?;
    run_firmware_tests(root)
}

fn find_nm_tool() -> Option<&'static str> {
    ["llvm-nm", "nm"].into_iter().find(|tool| {
        Command::new(tool)
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

fn parse_json_string(rest: &str) -> Option<String> {
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                '/' => out.push('/'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                other => out.push(other),
            },
            other => out.push(other),
        }
    }
    None
}

fn extract_cargo_executable(json_lines: &str, target_name: &str) -> Option<PathBuf> {
    let target_marker = format!("\"name\":\"{target_name}\"");
    for line in json_lines.lines() {
        if !line.contains("\"reason\":\"compiler-artifact\"") || !line.contains(&target_marker) {
            continue;
        }
        let (_, rest) = line.split_once("\"executable\":\"")?;
        let path = parse_json_string(rest)?;
        if !path.is_empty() {
            return Some(PathBuf::from(path));
        }
    }
    None
}

fn run_panic_free(root: &Path) -> Result<(), String> {
    let cargo_bin = cargo();
    let args = [
        "build",
        "--manifest-path",
        PANIC_FREE_MANIFEST,
        "--target",
        "x86_64-unknown-none",
        "--release",
        "--message-format=json-render-diagnostics",
    ];
    eprintln!("==> {} {}", cargo_bin, args.join(" "));
    let build = Command::new(&cargo_bin)
        .current_dir(root)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| format!("failed to run `{cargo_bin}`: {e}"))?;
    if !build.status.success() {
        return Err(format!(
            "command failed ({}): {} {}",
            build.status,
            cargo_bin,
            args.join(" ")
        ));
    }

    let stdout = String::from_utf8_lossy(&build.stdout);
    let elf = extract_cargo_executable(&stdout, "rflasher-panic-free").ok_or_else(|| {
        "could not determine linked rflasher-panic-free ELF path from cargo output".to_string()
    })?;
    let Some(nm) = find_nm_tool() else {
        return Err("neither `llvm-nm` nor `nm` found in PATH for panic-symbol audit".to_string());
    };
    eprintln!("==> {nm} -C {}", elf.display());
    let output = Command::new(nm)
        .args(["-C"])
        .arg(&elf)
        .output()
        .map_err(|e| format!("failed to run `{nm}`: {e}"))?;
    if !output.status.success() {
        return Err(format!("`{nm}` failed on {}", elf.display()));
    }
    let symbols = String::from_utf8_lossy(&output.stdout);
    let hits: Vec<&str> = symbols
        .lines()
        .filter(|line| {
            // `nm` outputs either `ADDR TYPE NAME...` (3+ fields) or `U NAME...` (2+ fields).
            let mut parts = line.split_whitespace();
            let symbol = match (parts.next(), parts.next()) {
                (Some("U" | "u"), Some(first)) => {
                    let mut name = String::from(first);
                    for rest in parts {
                        name.push(' ');
                        name.push_str(rest);
                    }
                    name
                }
                (Some(_), Some(_)) => parts.collect::<Vec<_>>().join(" "),
                _ => return false,
            };
            // Exclude the crate name itself (`rflasher_panic_free::...`) from matching.
            let stripped = symbol.replace("rflasher_panic_free", "");
            PANIC_SYMBOL_MARKERS
                .iter()
                .any(|marker| stripped.contains(marker))
        })
        .collect();
    if !hits.is_empty() {
        return Err(format!(
            "panic symbols linked into {}:\n{}",
            elf.display(),
            hits.join("\n")
        ));
    }
    Ok(())
}

fn run_wasm(root: &Path) -> Result<(), String> {
    let cargo_bin = cargo();
    let envs = [("RUSTFLAGS", "--cfg=web_sys_unstable_apis")];
    run_cmd(
        root,
        &cargo_bin,
        [
            "clippy",
            "--package",
            "rflasher-wasm",
            "--target",
            "wasm32-unknown-unknown",
            "--",
            "-D",
            "warnings",
        ],
        &envs,
    )?;
    run_cmd(
        root,
        &cargo_bin,
        [
            "build",
            "--package",
            "rflasher-wasm",
            "--target",
            "wasm32-unknown-unknown",
            "--release",
        ],
        &envs,
    )
}

fn run_miri(root: &Path) -> Result<(), String> {
    let suites: &[&[&str]] = &[
        &[
            "+nightly",
            "miri",
            "test",
            "-p",
            "rflasher-pci",
            "--features",
            "alloc",
            "--lib",
        ],
        &[
            "+nightly",
            "miri",
            "test",
            "-p",
            "rflasher-chip-types",
            "--lib",
        ],
        &[
            "+nightly",
            "miri",
            "test",
            "-p",
            "rflasher-core",
            "--lib",
            "--",
            "spi::",
            "wp::",
        ],
        &[
            "+nightly",
            "miri",
            "test",
            "-p",
            "rflasher-internal",
            "--lib",
            "--",
            "physmap::",
            "pci::",
            "amd_pci::",
            "amd_enable::",
            "amd_sb600spi::",
            "amd_spi100::tests::fifo_",
            "amd_spi100::tests::reserved_",
            "amd_spi100::tests::partial_",
            "amd_spi100::tests::sfdp_",
            "ichspi::tests::init_",
            "ichspi::tests::configuration_wait_polls_hardware_sequencer_without_status_writes",
            // Skip the two 4 MiB fake-flash tests (sound, but ~50s each under Miri).
            "--skip",
            "rom_protect_translation_and_enforcement",
            "--skip",
            "spi25_erase_write_read_roundtrip_and_4ba_rejection",
        ],
    ];

    for args in suites {
        run_cmd(root, "cargo", *args, &[])?;
    }
    Ok(())
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Result<Self, String> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| format!("system clock error: {e}"))?
            .as_nanos();
        let dir = env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir)
            .map_err(|e| format!("failed to create temp dir {}: {e}", dir.display()))?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn workspace_version(root: &Path) -> Result<String, String> {
    let cargo_toml = fs::read_to_string(root.join("Cargo.toml"))
        .map_err(|e| format!("failed to read root Cargo.toml: {e}"))?;
    let mut in_workspace_pkg = false;
    for line in cargo_toml.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_workspace_pkg = trimmed == "[workspace.package]";
            continue;
        }
        if in_workspace_pkg
            && let Some(rest) = trimmed.strip_prefix("version")
            && let Some(val) = rest.trim_start().strip_prefix('=')
        {
            let version = val.trim().trim_matches('"');
            if !version.is_empty() {
                return Ok(version.to_string());
            }
        }
    }
    Err("could not find [workspace.package] version in Cargo.toml".to_string())
}

fn run_package(root: &Path) -> Result<(), String> {
    let cargo_bin = cargo();
    run_cmd(
        root,
        &cargo_bin,
        ["package", "--workspace", "--allow-dirty", "--no-verify"],
        &[],
    )?;

    let version = workspace_version(root)?;
    let archive = root
        .join("target")
        .join("package")
        .join(format!("rflasher-chips-{version}.crate"));

    let expected_count = fs::read_dir(root.join("crates/rflasher-chips/data/vendors"))
        .map_err(|e| format!("failed to read vendor dir: {e}"))?
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().is_some_and(|ext| ext == "ron"))
        .count();

    let tar_list = Command::new("tar")
        .arg("-tzf")
        .arg(&archive)
        .stdout(Stdio::piped())
        .output()
        .map_err(|e| format!("failed to inspect {}: {e}", archive.display()))?;
    if !tar_list.status.success() {
        return Err(format!("tar -tzf failed on {}", archive.display()));
    }
    let listing = String::from_utf8_lossy(&tar_list.stdout);
    let vendor_count = listing
        .lines()
        .filter(|line| {
            line.contains("/data/vendors/")
                && line.ends_with(".ron")
                && !line
                    .split("/data/vendors/")
                    .nth(1)
                    .is_some_and(|tail| tail.contains('/'))
        })
        .count();

    if expected_count == 0 || vendor_count != expected_count {
        return Err(format!(
            "expected {expected_count} vendor database files in {}, found {vendor_count}",
            archive.display()
        ));
    }

    let tmp = TempDir::new("rflasher-pkg-check")?;
    run_cmd(
        root,
        "tar",
        [
            "-xzf",
            archive.to_str().ok_or("non-utf8 archive path")?,
            "-C",
            tmp.path().to_str().ok_or("non-utf8 temp dir path")?,
        ],
        &[],
    )?;

    let extracted = tmp.path().join(format!("rflasher-chips-{version}"));
    let cargo_dir = extracted.join(".cargo");
    fs::create_dir_all(&cargo_dir)
        .map_err(|e| format!("failed to create {}: {e}", cargo_dir.display()))?;
    let patch_config = format!(
        "[patch.crates-io]\n\
         rflasher-chip-defs = {{ path = \"{}/crates/rflasher-chip-defs\" }}\n\
         rflasher-chip-types = {{ path = \"{}/crates/rflasher-chip-types\" }}\n\
         rflasher-chips-codegen = {{ path = \"{}/crates/rflasher-chips-codegen\" }}\n",
        root.display(),
        root.display(),
        root.display(),
    );
    fs::write(cargo_dir.join("config.toml"), patch_config)
        .map_err(|e| format!("failed to write patch config: {e}"))?;

    run_cmd(
        &extracted,
        &cargo_bin,
        ["check", "--features", "static-chips"],
        &[],
    )
}
