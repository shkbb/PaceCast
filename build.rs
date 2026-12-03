use std::{
    env, fs, io,
    path::{Path, PathBuf},
    process::Command,
};

fn main() -> io::Result<()> {
    const ICON: &str = "assets/pacecast.ico";
    println!("cargo:rerun-if-changed={ICON}");
    println!("cargo:rerun-if-env-changed=PACECAST_FFMPEG");
    println!("cargo:rustc-check-cfg=cfg(embedded_ffmpeg)");

    let output = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo provides OUT_DIR"));

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return Ok(());
    }

    let icon = output.join("pacecast.ico");
    fs::copy(ICON, &icon)?;
    if let Some(ffmpeg) = env::var_os("PACECAST_FFMPEG") {
        let raw_len = fs::metadata(&ffmpeg)?.len();
        let cache = output.join(format!("ffmpeg-{raw_len}.xz"));
        if !cache.is_file() {
            let ok = ["python", "py", "python3"].into_iter().any(|py| {
                Command::new(py)
                    .arg("-c")
                    .arg("import sys,lzma,pathlib;pathlib.Path(sys.argv[2]).write_bytes(lzma.compress(pathlib.Path(sys.argv[1]).read_bytes(),preset=6))")
                    .arg(&ffmpeg)
                    .arg(&cache)
                    .status()
                    .is_ok_and(|s| s.success())
                    && cache.is_file()
            });
            if !ok {
                return Err(io::Error::other(
                    "Python is required at build time to XZ-compress FFmpeg",
                ));
            }
        }
        let xz = fs::read(&cache)?;
        let mut packed = raw_len.to_le_bytes().to_vec();
        packed.extend_from_slice(&xz);
        fs::write(output.join("ffmpeg.bin"), packed)?;
        println!("cargo:rustc-cfg=embedded_ffmpeg");
    }
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("gnu") {
        return compile_gnu(&output);
    }
    winresource::WindowsResource::new()
        .set("ProductName", "PaceCast")
        .set("FileDescription", "PaceCast")
        .set("OriginalFilename", "PaceCast.exe")
        .set_icon(&icon.to_string_lossy())
        .compile()
}

fn compile_gnu(output: &Path) -> io::Result<()> {
    let version = env!("CARGO_PKG_VERSION");
    let file_version = concat!(
        env!("CARGO_PKG_VERSION_MAJOR"),
        ",",
        env!("CARGO_PKG_VERSION_MINOR"),
        ",",
        env!("CARGO_PKG_VERSION_PATCH")
    );
    fs::write(
        output.join("pacecast.rc"),
        format!(
            r#"
1 ICON "pacecast.ico"
1 VERSIONINFO
FILEVERSION {file_version},0
PRODUCTVERSION {file_version},0
FILEOS 0x40004
FILETYPE 1
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904b0"
        BEGIN
            VALUE "FileDescription", "PaceCast"
            VALUE "FileVersion", "{version}"
            VALUE "OriginalFilename", "PaceCast.exe"
            VALUE "ProductName", "PaceCast"
            VALUE "ProductVersion", "{version}"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x409, 1200
    END
END
"#
        ),
    )?;

    // MinGW's resource compiler accepts file names relative to this directory.
    // Keep the repository path out of its command line so non-ASCII checkout paths work.
    let compiler = env::var_os("WINDRES").unwrap_or_else(|| "windres".into());
    let result = Command::new(compiler)
        .current_dir(output)
        .args([
            "--target",
            "pe-x86-64",
            "pacecast.rc",
            "pacecast-resource.o",
        ])
        .output()?;
    if !result.status.success() {
        return Err(io::Error::other(format!(
            "windres exited with {}: {}",
            result.status,
            String::from_utf8_lossy(&result.stderr)
        )));
    }
    println!(
        "cargo:rustc-link-arg={}",
        output.join("pacecast-resource.o").display()
    );
    Ok(())
}
