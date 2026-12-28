//! Finds newer versions of Iris on GitHub, and installs them over the running one.

use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;
use std::{fs, io};

use bytes::Bytes;
use http_body_util::{BodyExt, Empty};
use hyper::body::Incoming;
use hyper::header::{ACCEPT, HOST, LOCATION, USER_AGENT};
use hyper::{Request, Response, Uri};
use hyper_util::rt::TokioIo;
use iris_proto::auth::content_sha256;
use rustls::pki_types::ServerName;
use serde::Deserialize;
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tokio_util::task::AbortOnDropHandle;

use crate::client::ring_provider;

pub const CURRENT: &str = env!("CARGO_PKG_VERSION");
const LATEST: &str = "https://api.github.com/repos/eitchtee/iris/releases/latest";
const CHECKSUMS: &str = "SHA256SUMS.txt";
/// For each answer, and then for each piece of it.
const TIMEOUT: Duration = Duration::from_secs(15);
const MAX_REDIRECTS: usize = 5;
/// Far more than the description of a release or its checksums need.
const MAX_TEXT: u64 = 4 << 20;

/// Ordered as Semantic Versioning says: by number, and a prerelease before its release.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Version {
    numbers: [u64; 3],
    released: bool,
    prerelease: Vec<Identifier>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Identifier {
    Number(u64),
    Text(String),
}

impl Version {
    fn parse(tag: &str) -> Option<Self> {
        let version = tag.strip_prefix('v').unwrap_or(tag);
        let version = version
            .split_once('+')
            .map_or(version, |(version, _)| version);
        let (numbers, prerelease) = match version.split_once('-') {
            Some((numbers, prerelease)) => (numbers, Some(prerelease)),
            None => (version, None),
        };
        let numbers: Vec<u64> = numbers
            .split('.')
            .map(parse_number)
            .collect::<Option<_>>()?;
        let identifiers = prerelease.map(|text| text.split('.').map(Identifier::parse).collect());
        Some(Self {
            numbers: numbers.try_into().ok()?,
            released: prerelease.is_none(),
            prerelease: identifiers.unwrap_or(Some(Vec::new()))?,
        })
    }
}

impl Identifier {
    fn parse(text: &str) -> Option<Self> {
        let valid = |c: char| c.is_ascii_alphanumeric() || c == '-';
        if text.is_empty() || !text.chars().all(valid) {
            return None;
        }
        Some(parse_number(text).map_or_else(|| Self::Text(text.into()), Self::Number))
    }
}

/// Unlike `str::parse`, takes no sign.
fn parse_number(text: &str) -> Option<u64> {
    let digits = text.bytes().all(|byte| byte.is_ascii_digit());
    digits.then(|| text.parse().ok())?
}

#[derive(Debug, Clone, Deserialize)]
pub struct Release {
    pub tag_name: String,
    pub html_url: String,
    /// The release notes.
    pub body: Option<String>,
    pub assets: Vec<Asset>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Asset {
    pub name: String,
    pub browser_download_url: String,
    pub size: u64,
}

/// A newer version that this computer can install.
#[derive(Debug, Clone)]
pub struct Update {
    pub release: Release,
    asset: Asset,
    checksums: Option<Asset>,
}

impl Update {
    /// `None` if the release is not newer than `current`.
    fn from_release(
        release: Release,
        current: &str,
        asset_name: &str,
    ) -> Result<Option<Self>, String> {
        let tag = &release.tag_name;
        let latest = Version::parse(tag)
            .ok_or_else(|| format!("The latest release has no version: {tag}"))?;
        if Version::parse(current).is_some_and(|current| latest <= current) {
            return Ok(None);
        }
        let find = |name: &str| {
            release
                .assets
                .iter()
                .find(|asset| asset.name == name)
                .cloned()
        };
        let asset = find(asset_name).ok_or_else(|| format!("{tag} comes without {asset_name}"))?;
        let checksums = find(CHECKSUMS);
        Ok(Some(Self {
            release,
            asset,
            checksums,
        }))
    }

    /// Without the `v` of the tag.
    pub fn version(&self) -> &str {
        let tag = &self.release.tag_name;
        tag.strip_prefix('v').unwrap_or(tag)
    }
}

/// What to start once this program has ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    program: OsString,
    args: Vec<OsString>,
}

impl Launch {
    pub(crate) fn new(
        program: impl Into<OsString>,
        args: impl IntoIterator<Item = OsString>,
    ) -> Self {
        Self {
            program: program.into(),
            args: args.into_iter().collect(),
        }
    }

    pub fn start(&self) -> io::Result<()> {
        let mut command = Command::new(&self.program);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;

            // Hides the console of the installer's helper. Windows ignores it for apps like Iris.
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;

            // If Iris started on login, launchd ends whatever is left in its process group.
            command.process_group(0);
        }
        command
            .args(&self.args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(drop)
    }
}

/// Looks for a newer version. The error is for the user, if they asked.
pub async fn check() -> Result<Option<Update>, String> {
    let exe = std::env::current_exe().map_err(message)?;
    let asset = platform::asset_name(&exe).ok_or("There are no updates for this system")?;
    let json = fetch(LATEST, MAX_TEXT, |_| {}).await?;
    let release = serde_json::from_slice(&json).map_err(message)?;
    Update::from_release(release, CURRENT, asset)
}

/// Replaces the installed app, or prepares its installer. Quit and start the result after.
/// `data_dir` has the pairings for the service, and `progress` gets the percentage that is
/// downloaded.
pub async fn install(
    update: Update,
    data_dir: PathBuf,
    mut progress: impl FnMut(u64),
) -> Result<Launch, String> {
    let exe = std::env::current_exe().map_err(message)?;
    // Before the download, which would be for nothing.
    platform::can_replace(&exe)?;
    let Update {
        asset, checksums, ..
    } = update;
    let checksums = match checksums {
        Some(checksums) => {
            let text = fetch(&checksums.browser_download_url, MAX_TEXT, |_| {}).await?;
            Some(String::from_utf8(text).map_err(message)?)
        }
        None => None,
    };
    let mut shown = None;
    let content = fetch(&asset.browser_download_url, asset.size, |done| {
        let percent = done * 100 / asset.size.max(1);
        if shown.replace(percent) != Some(percent) {
            progress(percent);
        }
    })
    .await?;
    verify(&content, &asset, checksums.as_deref())?;
    tokio::task::spawn_blocking(move || {
        let folder = tempfile::Builder::new()
            .prefix("iris-update-")
            .tempdir()
            .map_err(message)?;
        let file = folder.path().join(&asset.name);
        fs::write(&file, content).map_err(message)?;
        platform::install(&exe, &data_dir, folder, &file)
    })
    .await
    .map_err(message)?
}

fn verify(content: &[u8], asset: &Asset, checksums: Option<&str>) -> Result<(), String> {
    let name = &asset.name;
    if content.is_empty() || content.len() as u64 != asset.size {
        return Err(format!("The download of {name} is incomplete"));
    }
    let Some(checksums) = checksums else {
        return Ok(());
    };
    let expected = expected_hash(checksums, name)
        .ok_or_else(|| format!("{CHECKSUMS} does not list {name}"))?;
    let hash = content_sha256(content).map(|byte| format!("{byte:02x}"));
    if !hash.concat().eq_ignore_ascii_case(expected) {
        return Err(format!(
            "The download of {name} does not match its checksum"
        ));
    }
    Ok(())
}

/// Reads the output of `sha256sum`, which marks binary files with an asterisk.
fn expected_hash<'a>(checksums: &'a str, name: &str) -> Option<&'a str> {
    checksums.lines().find_map(|line| {
        let (hash, file) = line.trim().split_once(char::is_whitespace)?;
        let file = file.trim_start();
        (file.strip_prefix('*').unwrap_or(file) == name).then_some(hash)
    })
}

/// Gets at most `limit` bytes, following redirects. `progress` gets the number of bytes so far.
async fn fetch(url: &str, limit: u64, mut progress: impl FnMut(u64)) -> Result<Vec<u8>, String> {
    let mut url = url.to_owned();
    for _ in 0..=MAX_REDIRECTS {
        let (mut response, _connection) = timeout(TIMEOUT, get(&url))
            .await
            .map_err(message)
            .and_then(|answer| answer)
            .map_err(|_| unreachable())?;
        let status = response.status();
        if status.is_redirection() {
            let location = response.headers().get(LOCATION);
            url = location
                .and_then(|location| location.to_str().ok())
                .ok_or("GitHub redirected to nowhere")?
                .to_owned();
            continue;
        }
        if matches!(status.as_u16(), 401 | 403 | 404) {
            return Err(unreachable());
        }
        if !status.is_success() {
            return Err(format!("GitHub answered {status}"));
        }
        let mut content = Vec::new();
        while let Some(frame) = timeout(TIMEOUT, response.frame())
            .await
            .map_err(|_| "The download stopped")?
        {
            let Ok(data) = frame.map_err(message)?.into_data() else {
                continue;
            };
            content.extend_from_slice(&data);
            if content.len() as u64 > limit {
                return Err("GitHub sent more than expected".into());
            }
            progress(content.len() as u64);
        }
        return Ok(content);
    }
    Err("GitHub redirected too often".into())
}

fn unreachable() -> String {
    "Could not reach GitHub Releases (private repository or offline)".into()
}

/// The second value moves the bytes, so it has to live as long as the response.
// shortcut: connects directly, add proxy support if users behind one need updates.
async fn get(url: &str) -> Result<(Response<Incoming>, AbortOnDropHandle<()>), String> {
    let uri: Uri = url.parse().map_err(message)?;
    let host = uri.host().ok_or("No host")?;
    if uri.scheme_str() != Some("https") {
        return Err("Not HTTPS".into());
    }
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let tls = rustls::ClientConfig::builder_with_provider(ring_provider())
        .with_safe_default_protocol_versions()
        .map_err(message)?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let name = ServerName::try_from(host.to_owned()).map_err(message)?;
    let tcp = TcpStream::connect((host, uri.port_u16().unwrap_or(443)))
        .await
        .map_err(message)?;
    let stream = TlsConnector::from(Arc::new(tls))
        .connect(name, tcp)
        .await
        .map_err(message)?;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(message)?;
    let connection = AbortOnDropHandle::new(tokio::spawn(async move {
        // The request and the response body report its errors.
        let _ = connection.await;
    }));
    let path = uri.path_and_query().map_or("/", |path| path.as_str());
    let request = Request::get(path)
        .header(HOST, host)
        .header(USER_AGENT, format!("Iris/{CURRENT}"))
        .header(ACCEPT, "application/vnd.github+json")
        .body(Empty::<Bytes>::new())
        .map_err(message)?;
    let response = sender.send_request(request).await.map_err(message)?;
    Ok((response, connection))
}

/// Where [`swap`] keeps the previous version.
fn old_path(current: &Path) -> PathBuf {
    let mut old = current.as_os_str().to_owned();
    old.push(".old");
    old.into()
}

fn remove(path: &Path) -> io::Result<()> {
    let removed = if path.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    };
    match removed {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        removed => removed,
    }
}

/// Moves `current` aside, which works while it runs, and lets `place` put the new version there.
/// If that fails, `current` comes back.
#[cfg(any(windows, target_os = "macos", test))]
fn swap(current: &Path, place: impl FnOnce(&Path) -> Result<(), String>) -> Result<(), String> {
    let old = old_path(current);
    let failed = |error: io::Error| format!("Could not replace {}: {error}", current.display());
    remove(&old).map_err(failed)?;
    fs::rename(current, &old).map_err(failed)?;
    place(current).map_err(|error| {
        let restored = remove(current).and_then(|()| fs::rename(&old, current));
        match restored {
            Ok(()) => format!("Could not install the update: {error}"),
            Err(_) => format!(
                "Could not install the update: {error}. The previous version is at {}",
                old.display()
            ),
        }
    })
}

/// Removes what an update left behind. Blocks while the previous version still ends.
pub fn cleanup_old_binary() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    for _ in 0..10 {
        if remove(&old_path(&exe)).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn message(error: impl ToString) -> String {
    error.to_string()
}

/// Opens `bundle` once the process `old` has ended, because macOS may otherwise bring that one to
/// the front, or refuse.
#[cfg(any(target_os = "macos", test))]
fn open_after(old: u32, bundle: &Path) -> Launch {
    const SCRIPT: &str = r#"i=0
while kill -0 "$1" 2>/dev/null && [ "$i" -lt 100 ]; do sleep 0.1; i=$((i+1)); done
exec /usr/bin/open -n "$2""#;
    let args = [
        "-c".into(),
        SCRIPT.into(),
        "iris-update".into(),
        old.to_string().into(),
        bundle.into(),
    ];
    Launch::new("/bin/sh", args)
}

#[cfg(windows)]
mod platform {
    use std::path::{Path, PathBuf};

    use iris_host::self_install;
    use tempfile::TempDir;

    use super::{message, swap, Launch};

    const INSTALLER: &str = "Iris-windows-x86_64.msi";
    const PORTABLE: &str = "Iris-windows-x86_64.exe";

    pub fn asset_name(exe: &Path) -> Option<&'static str> {
        let folders = ["ProgramFiles", "ProgramW6432"].map(std::env::var_os);
        let folders = folders.into_iter().flatten().map(PathBuf::from);
        cfg!(target_arch = "x86_64").then(|| asset_for(exe, folders))
    }

    pub(super) fn asset_for(
        exe: &Path,
        program_files: impl IntoIterator<Item = PathBuf>,
    ) -> &'static str {
        let lower = |path: &Path| PathBuf::from(path.to_string_lossy().to_lowercase());
        let exe = lower(exe);
        let mut folders = program_files.into_iter();
        if folders.any(|folder| exe.starts_with(lower(&folder))) {
            INSTALLER
        } else {
            PORTABLE
        }
    }

    pub fn can_replace(_: &Path) -> Result<(), String> {
        Ok(())
    }

    pub fn install(
        exe: &Path,
        data_dir: &Path,
        folder: TempDir,
        file: &Path,
    ) -> Result<Launch, String> {
        if file.extension().is_some_and(|extension| extension == "msi") {
            let script = installer_script(std::process::id(), file, exe, data_dir)?;
            let launch = open_after_installer(file, exe)?;
            // While Iris still runs, so that a remote user can answer too, and stays connected if
            // nobody does.
            self_install::start_elevated_script(&script)?;
            // The launch removes it.
            let _ = folder.keep();
            return Ok(launch);
        }
        swap(exe, |to| std::fs::copy(file, to).map(drop).map_err(message))?;
        Ok(Launch::new(exe, []))
    }

    /// Runs the installer once the process `old` has ended and freed `exe`, and replaces the
    /// service too, if there is one, which would ask for administrator rights again. Removes the
    /// installer when done.
    pub(super) fn installer_script(
        old: u32,
        msi: &Path,
        exe: &Path,
        data_dir: &Path,
    ) -> Result<String, String> {
        let arguments = quoted(format!("/i \"{}\" /passive /norestart", msi.display()).as_ref())?;
        let service = quoted(self_install::install_parameters(data_dir).as_ref())?;
        let (msi, exe) = (quoted(msi)?, quoted(exe)?);
        // 3010 is success too, but some file waits for a restart of Windows. The service's
        // installer shows its errors, which nobody may be there to close.
        Ok(format!(
            "try {{ \
             Wait-Process -Id {old} -Timeout 30 -ErrorAction SilentlyContinue; \
             $installer = Start-Process msiexec.exe -ArgumentList {arguments} -Wait -PassThru; \
             if ($installer.ExitCode -in 0, 3010 -and \
             (Get-Service IrisHostService -ErrorAction SilentlyContinue)) {{ \
             $service = Start-Process -FilePath {exe} -ArgumentList {service} -PassThru; \
             $service.WaitForExit(90000) }} \
             }} finally {{ Remove-Item -LiteralPath {msi} -Force }}"
        ))
    }

    /// Opens `exe`, without administrator rights, once [`installer_script`] has removed `msi`. Also
    /// if the update failed: the previous version is back then, and clients need Iris to be open.
    pub(super) fn open_after_installer(msi: &Path, exe: &Path) -> Result<Launch, String> {
        let folder = quoted(msi.parent().ok_or("The installer has no folder")?)?;
        let (msi, exe) = (quoted(msi)?, quoted(exe)?);
        // Ten minutes at most, in case the script was ended.
        let script = format!(
            "for ($i = 0; $i -lt 1200 -and (Test-Path -LiteralPath {msi}); $i++) \
             {{ Start-Sleep -Milliseconds 500 }}; \
             Remove-Item -LiteralPath {folder} -Recurse -Force -ErrorAction SilentlyContinue; \
             Start-Process -FilePath {exe}"
        );
        let options = ["-NoProfile", "-NonInteractive", "-Command"].map(Into::into);
        let args = options.into_iter().chain([script.into()]);
        Ok(Launch::new("powershell.exe", args))
    }

    /// As text that PowerShell takes literally. It ends such text at curly quotes too.
    fn quoted(path: &Path) -> Result<String, String> {
        let path = path.to_str().ok_or("The path is not valid Unicode")?;
        let mut text = String::from("'");
        for c in path.chars() {
            if matches!(c, '\'' | '\u{2018}'..='\u{201b}') {
                text.push(c);
            }
            text.push(c);
        }
        text.push('\'');
        Ok(text)
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::path::Path;
    use std::process::Command;

    use tempfile::TempDir;

    use super::{message, old_path, open_after, remove, swap, Launch};

    pub fn asset_name(_: &Path) -> Option<&'static str> {
        cfg!(target_arch = "aarch64").then_some("Iris-macos-arm64.dmg")
    }

    /// The `Iris.app` that `exe` is in.
    fn bundle(exe: &Path) -> Result<&Path, String> {
        // From the disk image, or where macOS runs a downloaded app that was not moved.
        let path = exe.to_string_lossy();
        if path.starts_with("/Volumes/") || path.contains("/AppTranslocation/") {
            return Err("Move Iris to Applications first".into());
        }
        exe.ancestors()
            .nth(3)
            .filter(|bundle| {
                bundle
                    .extension()
                    .is_some_and(|extension| extension == "app")
            })
            .ok_or_else(|| "Only Iris.app can be updated".into())
    }

    pub fn can_replace(exe: &Path) -> Result<(), String> {
        bundle(exe).map(drop)
    }

    pub fn install(exe: &Path, _: &Path, folder: TempDir, file: &Path) -> Result<Launch, String> {
        let bundle = bundle(exe)?;
        let mount = folder.path().join("mount");
        std::fs::create_dir(&mount).map_err(message)?;
        run(Command::new("/usr/bin/hdiutil")
            .arg("attach")
            .arg(file)
            .args(["-nobrowse", "-readonly", "-mountpoint"])
            .arg(&mount))?;
        let installed = replace(bundle, &mount.join("Iris.app"));
        let detached = run(Command::new("/usr/bin/hdiutil").arg("detach").arg(&mount));
        if detached.is_err() {
            // Something looks at the new files, such as Spotlight.
            let _ = run(Command::new("/usr/bin/hdiutil")
                .args(["detach", "-force"])
                .arg(&mount));
        }
        installed?;
        Ok(open_after(std::process::id(), bundle))
    }

    fn replace(bundle: &Path, new: &Path) -> Result<(), String> {
        if !new.is_dir() {
            return Err("The disk image has no Iris.app".into());
        }
        swap(bundle, |to| {
            run(Command::new("/usr/bin/ditto").arg(new).arg(to))
        })?;
        // The next update removes it otherwise.
        let _ = remove(&old_path(bundle));
        Ok(())
    }

    fn run(command: &mut Command) -> Result<(), String> {
        let output = command.output().map_err(message)?;
        if output.status.success() {
            return Ok(());
        }
        let program = command.get_program().to_string_lossy();
        let error = String::from_utf8_lossy(&output.stderr);
        Err(format!("{program} failed: {}", error.trim()))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn only_a_bundle_that_stays_is_replaced() {
            let exe = Path::new("/Applications/Iris.app/Contents/MacOS/iris-app");
            assert_eq!(bundle(exe).unwrap(), Path::new("/Applications/Iris.app"));
            for exe in [
                "/Volumes/Iris/Iris.app/Contents/MacOS/iris-app",
                "/private/var/folders/x/AppTranslocation/1/d/Iris.app/Contents/MacOS/iris-app",
                "/Users/me/iris/target/release/iris-app",
            ] {
                assert!(bundle(Path::new(exe)).is_err(), "{exe}");
            }
        }

        #[test]
        fn macs_get_the_disk_image() {
            let asset = asset_name(Path::new("/Applications/Iris.app/Contents/MacOS/iris-app"));
            let expected = cfg!(target_arch = "aarch64").then_some("Iris-macos-arm64.dmg");
            assert_eq!(asset, expected);
        }
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod platform {
    use std::path::Path;

    use tempfile::TempDir;

    use super::Launch;

    pub fn asset_name(_: &Path) -> Option<&'static str> {
        None
    }

    pub fn can_replace(_: &Path) -> Result<(), String> {
        Err("There are no updates for this system".into())
    }

    pub fn install(exe: &Path, _: &Path, _: TempDir, _: &Path) -> Result<Launch, String> {
        can_replace(exe).map(|()| Launch::new(exe, []))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const NAME: &str = "Iris-windows-x86_64.exe";
    /// Of "abc", from FIPS 180-2.
    const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    fn asset(name: &str, size: u64) -> Asset {
        Asset {
            name: name.into(),
            browser_download_url: format!("https://example.com/{name}"),
            size,
        }
    }

    fn release(tag: &str, assets: Vec<Asset>) -> Release {
        Release {
            tag_name: tag.into(),
            html_url: String::new(),
            body: None,
            assets,
        }
    }

    pub(crate) fn update(tag: &str) -> Update {
        let release = release(tag, vec![asset(NAME, 3)]);
        Update::from_release(release, "0.0.1", NAME)
            .unwrap()
            .unwrap()
    }

    #[test]
    fn versions_are_ordered() {
        let ordered = [
            "v0.1.9",
            "0.1.10-alpha",
            "0.1.10-alpha.1",
            "v0.1.10-rc.1",
            "0.1.10-rc.2",
            "0.1.10-rc.10",
            "v0.1.10",
            "0.1.11",
            "0.2.0",
            "1.0.0",
        ];
        let versions = ordered.map(|tag| Version::parse(tag).unwrap());
        assert!(versions.is_sorted_by(|a, b| a < b), "{versions:?}");
        for same in ["0.1.10", "v0.1.10+build.5"] {
            assert_eq!(Version::parse(same), Version::parse("v0.1.10"));
        }
        assert!(Version::parse(CURRENT).is_some());
    }

    #[test]
    fn malformed_tags_are_no_versions() {
        for tag in [
            "",
            "v",
            "latest",
            "1.2",
            "1.2.3.4",
            "1.2.x",
            "1..3",
            "+1.2.3",
            "1.+2.3",
            "1.2.3-",
            "1.2.3-rc..1",
            "vv1.2.3",
            " 1.2.3",
        ] {
            assert_eq!(Version::parse(tag), None, "{tag}");
        }
    }

    #[test]
    fn only_newer_releases_with_a_file_for_this_system_are_updates() {
        let find = |tag, name| {
            let assets = vec![asset(NAME, 3), asset(CHECKSUMS, 9)];
            Update::from_release(release(tag, assets), "0.1.10", name)
        };
        for tag in ["v0.1.9", "v0.1.10", "v0.1.10-rc.1"] {
            assert!(find(tag, NAME).unwrap().is_none(), "{tag}");
        }
        let found = find("v0.1.11", NAME).unwrap().unwrap();
        assert_eq!(found.version(), "0.1.11");
        assert_eq!(found.asset, asset(NAME, 3));
        assert_eq!(found.checksums, Some(asset(CHECKSUMS, 9)));
        assert!(find("v0.1.11", "Iris-macos-arm64.dmg").is_err());
        assert!(find("nightly", NAME).is_err());
    }

    #[test]
    fn the_answer_of_github_is_read() {
        let json = r#"{"tag_name": "v0.1.11", "html_url": "https://github.com/x", "id": 1,
            "body": "Notes", "assets": [{"name": "a", "size": 3, "state": "uploaded",
            "browser_download_url": "https://example.com/a"}]}"#;
        let release: Release = serde_json::from_str(json).unwrap();
        assert_eq!(release.tag_name, "v0.1.11");
        assert_eq!(release.body.as_deref(), Some("Notes"));
        assert_eq!(release.assets, [asset("a", 3)]);
    }

    #[test]
    fn downloads_must_match_their_checksum() {
        let zeros = "0".repeat(64);
        let sums = format!("{zeros}  Iris-macos-arm64.dmg\r\n{ABC}  {NAME}\r\n");
        let file = asset(NAME, 3);
        assert_eq!(verify(b"abc", &file, Some(&sums)), Ok(()));
        let binary = format!("{} *{NAME}", ABC.to_uppercase());
        assert_eq!(verify(b"abc", &file, Some(&binary)), Ok(()));
        assert_eq!(verify(b"abc", &file, None), Ok(()));

        assert!(verify(b"abd", &file, Some(&sums)).is_err());
        let unlisted = format!("{ABC}  other-{NAME}\n");
        for sums in [unlisted.as_str(), "", "damaged"] {
            assert!(verify(b"abc", &file, Some(sums)).is_err(), "{sums}");
        }
        assert!(verify(b"ab", &file, None).is_err());
        assert!(verify(b"", &asset(NAME, 0), None).is_err());
    }

    #[test]
    fn a_failed_update_brings_the_old_version_back() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("iris-app.exe");
        let old = dir.path().join("iris-app.exe.old");
        fs::write(&exe, "1").unwrap();
        // From an update before.
        fs::write(&old, "0").unwrap();

        let failed = swap(&exe, |to| {
            assert_eq!(fs::read(&old).unwrap(), b"1");
            fs::write(to, "half").unwrap();
            Err("disk full".into())
        });
        assert!(failed.unwrap_err().contains("disk full"));
        assert_eq!(fs::read(&exe).unwrap(), b"1");
        assert!(!old.exists());

        swap(&exe, |to| fs::write(to, "2").map_err(message)).unwrap();
        assert_eq!(fs::read(&exe).unwrap(), b"2");
        assert_eq!(fs::read(&old).unwrap(), b"1");

        assert!(swap(&dir.path().join("missing"), |_| Ok(())).is_err());
    }

    #[test]
    fn whole_folders_are_swapped_too() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("Iris.app");
        let place = |text: &'static str| {
            move |to: &Path| {
                fs::create_dir(to).unwrap();
                fs::write(to.join("file"), text).map_err(message)
            }
        };
        place("1")(&app).unwrap();
        for text in ["2", "3"] {
            swap(&app, place(text)).unwrap();
            assert_eq!(fs::read_to_string(app.join("file")).unwrap(), text);
        }
        remove(&old_path(&app)).unwrap();
        assert!(!dir.path().join("Iris.app.old").exists());
    }

    #[test]
    fn cleaning_up_removes_only_the_old_binary() {
        let exe = std::env::current_exe().unwrap();
        fs::write(old_path(&exe), "old").unwrap();
        // The second time there is nothing to remove.
        for _ in 0..2 {
            cleanup_old_binary();
            assert!(!old_path(&exe).exists());
            assert!(exe.exists());
        }
    }

    #[cfg(windows)]
    #[test]
    fn an_installed_app_gets_the_installer() {
        let folders = || [PathBuf::from(r"C:\Program Files")];
        for (exe, expected) in [
            (
                r"C:\Program Files\Iris\iris-app.exe",
                "Iris-windows-x86_64.msi",
            ),
            (
                r"c:\PROGRAM FILES\iris\iris-app.exe",
                "Iris-windows-x86_64.msi",
            ),
            (r"C:\Program Files Portable\iris-app.exe", NAME),
            (r"D:\Tools\iris-app.exe", NAME),
        ] {
            assert_eq!(platform::asset_for(Path::new(exe), folders()), expected);
        }
    }

    #[test]
    fn macs_open_the_new_app_after_the_old_one_ended() {
        let bundle = Path::new("/Applications/My Apps/Iris.app");
        let launch = open_after(42, bundle);
        assert_eq!(launch.program, "/bin/sh");
        let script = launch.args[1].to_str().unwrap();
        let wait = script.find(r#"kill -0 "$1""#).unwrap();
        let open = script.find(r#"/usr/bin/open -n "$2""#).unwrap();
        assert!(wait < open);
        // `$0` comes first.
        assert_eq!(launch.args[3..], [OsString::from("42"), bundle.into()]);
    }

    #[cfg(windows)]
    #[test]
    fn one_approval_covers_the_app_and_the_service() {
        let msi = Path::new(r"C:\Users\Ana O'Neil\Temp\iris-update-x\Iris.msi");
        let exe = Path::new(r"C:\Program Files\Iris\iris-app.exe");
        let data_dir = Path::new(r"C:\Users\Ana O'Neil\Iris");
        let script = platform::installer_script(42, msi, exe, data_dir).unwrap();
        let steps = [
            "Wait-Process -Id 42 ",
            r#"msiexec.exe -ArgumentList '/i "C:\Users\Ana O''Neil\Temp\iris-update-x\Iris.msi" /passive"#,
            "if ($installer.ExitCode -in 0, 3010 -and (Get-Service IrisHostService ",
            r#"'C:\Program Files\Iris\iris-app.exe' -ArgumentList '--install-service --import-pairings-from "C:\Users\Ana O''Neil\Iris\."'"#,
            r"finally { Remove-Item -LiteralPath 'C:\Users\Ana O''Neil\Temp\iris-update-x\Iris.msi'",
        ];
        let found = steps.map(|step| script.find(step).unwrap_or_else(|| panic!("{step}")));
        assert!(found.is_sorted(), "{script}");
    }

    #[cfg(windows)]
    #[test]
    fn the_app_opens_once_the_installer_is_gone() {
        let dir = tempfile::Builder::new()
            .prefix("O'Neil ")
            .tempdir()
            .unwrap();
        let folder = dir.path().join("iris-update-x");
        fs::create_dir(&folder).unwrap();
        let msi = folder.join("Iris.msi");
        fs::write(&msi, "2").unwrap();
        // Stands in for the app, and ends at once.
        let exe = std::env::var("ComSpec")
            .unwrap()
            .replace("cmd.exe", "whoami.exe");
        let launch = platform::open_after_installer(&msi, Path::new(&exe)).unwrap();
        let mut helper = Command::new(&launch.program)
            .args(&launch.args)
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_secs(2));
        assert!(helper.try_wait().unwrap().is_none());
        fs::remove_file(&msi).unwrap();
        assert!(helper.wait().unwrap().success());
        assert!(!folder.exists());
    }

    #[cfg(windows)]
    #[test]
    fn a_portable_app_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("iris-app.exe");
        fs::write(&exe, "1").unwrap();
        let folder = tempfile::tempdir_in(dir.path()).unwrap();
        let file = folder.path().join(NAME);
        fs::write(&file, "2").unwrap();

        let launch = platform::install(&exe, dir.path(), folder, &file).unwrap();
        assert_eq!(launch, Launch::new(&exe, []));
        assert!(!file.exists());
        assert_eq!(fs::read(&exe).unwrap(), b"2");
        assert_eq!(fs::read(old_path(&exe)).unwrap(), b"1");
    }
}
