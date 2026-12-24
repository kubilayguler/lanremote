//! Installs VB-Cable (VB-Audio's free virtual audio cable) on the host so the client
//! microphone can be played into it. Download and install happen only after the host user
//! approves in the launcher; Windows then shows its own admin (UAC) prompt.
use anyhow::{Context, Result, bail};
use std::os::windows::process::CommandExt;
use std::process::Command;

const URL: &str = "https://download.vb-audio.com/Download_CABLE/VBCABLE_Driver_Pack46.zip";
const SETUP: &str = "VBCABLE_Setup_x64.exe";
/// Publisher named in the Authenticode certificate of VB-Audio's installer.
const SIGNER: &str = "BUREL VINCENT";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn hidden(program: &str) -> Command {
    let mut c = Command::new(program);
    c.creation_flags(CREATE_NO_WINDOW);
    c
}

/// Downloads, verifies the publisher signature, and runs the installer elevated and silent.
pub fn install() -> Result<()> {
    let dir = crate::config::app_dir("APPDATA").join("cable");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let zip = dir.join("pack.zip");

    let out = hidden("curl.exe")
        .args(["-sSL", "--fail", "--connect-timeout", "10", "--max-time", "180", "-o"])
        .arg(&zip)
        .arg(URL)
        .output()
        .context("curl.exe")?;
    if !out.status.success() {
        bail!("VB-Cable indirilemedi (internet bağlantısı?)");
    }
    // Windows' own bsdtar reads zip files.
    let windir = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
    let out = hidden(&format!("{windir}\\System32\\tar.exe"))
        .arg("-xf")
        .arg(&zip)
        .arg("-C")
        .arg(&dir)
        .output()
        .context("tar.exe")?;
    if !out.status.success() {
        bail!("VB-Cable paketi açılamadı");
    }
    let exe = dir.join(SETUP);
    if !exe.exists() {
        bail!("{SETUP} pakette yok");
    }

    let quote = |p: &std::path::Path| p.display().to_string().replace('\'', "''");
    let script = format!(
        "$s = Get-AuthenticodeSignature -LiteralPath '{exe}'; \
         if ($s.Status -ne 'Valid' -or $s.SignerCertificate.Subject -notlike '*{SIGNER}*') {{ exit 2 }}; \
         try {{ $p = Start-Process -FilePath '{exe}' -WorkingDirectory '{dir}' -ArgumentList '-i','-h' \
         -Verb RunAs -Wait -PassThru; exit $p.ExitCode }} catch {{ exit 3 }}",
        exe = quote(&exe),
        dir = quote(&dir),
    );
    let status = hidden("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .status()
        .context("powershell.exe")?;
    let _ = std::fs::remove_dir_all(&dir);
    match status.code() {
        Some(0) => Ok(()),
        Some(2) => bail!("VB-Cable kurulum dosyasının imzası geçersiz, kurulmadı"),
        Some(3) => bail!("Yönetici izni verilmedi"),
        c => bail!("VB-Cable kurulumu başarısız (kod {c:?})"),
    }
}
