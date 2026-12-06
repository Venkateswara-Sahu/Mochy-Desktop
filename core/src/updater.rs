// updates from github releases, finds a newer version for this computer, downloads it and swaps it in when the app closes

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub const REPO: &str = "ryukeicii/Mochy-Desktop";

#[derive(Clone, Debug)]
pub struct Release {
    pub version: String,
    pub notes: String,
    pub page: String,
    pub asset_url: Option<String>,
    pub asset_name: Option<String>,
    pub size: u64,
}

// a downloaded update, unpacked and ready to put in place
#[derive(Clone, Debug)]
pub struct Prepared {
    pub version: String,
    // the new app, a .app bundle on the mac and the program file elsewhere
    pub path: PathBuf,
}

// the words a release asset for this computer carries in its name, best first, and a universal mac build runs on either chip
pub fn platform_words() -> &'static [&'static str] {
    if cfg!(target_os = "macos") {
        if cfg!(target_arch = "aarch64") {
            &["macos-arm64", "macos-universal"]
        } else {
            &["macos-x86_64", "macos-universal"]
        }
    } else if cfg!(target_os = "windows") {
        // a 32-bit windows can't run the 64-bit program, so it only ever takes its own
        if cfg!(target_arch = "x86") {
            &["windows-x86"]
        } else {
            &["windows-x64"]
        }
    } else if cfg!(target_arch = "aarch64") {
        &["linux-arm64"]
    } else {
        &["linux-x64"]
    }
}

// true when a is a later version than b, and 1.2.0.3 counts as a preview after 1.2.0
pub fn newer(a: &str, b: &str) -> bool {
    let parts = |v: &str| -> Vec<u64> {
        v.trim().trim_start_matches(['v', 'V']).split(['.', '-', '+']).map(|p| p.chars().take_while(char::is_ascii_digit).collect::<String>().parse().unwrap_or(0)).collect()
    };
    let (x, y) = (parts(a), parts(b));
    for i in 0..x.len().max(y.len()).max(4) {
        let (p, q) = (x.get(i).copied().unwrap_or(0), y.get(i).copied().unwrap_or(0));
        if p != q {
            return p > q;
        }
    }
    false
}

// the newest release later than the running one, or none when this is already the latest
pub async fn check(http: &reqwest::Client, current: &str, previews: bool) -> Result<Option<Release>, String> {
    let response = http
        .get(format!("https://api.github.com/repos/{REPO}/releases?per_page=15"))
        .header("User-Agent", "Mochy-Desktop")
        .header("Accept", "application/vnd.github+json")
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|_| "Couldn't reach GitHub. Check your connection.".to_string())?;
    if !response.status().is_success() {
        return Err("GitHub didn't answer just now. Try again in a bit.".into());
    }
    let list: Value = response.json().await.map_err(|_| "GitHub sent something unexpected.".to_string())?;
    let words = platform_words();
    let best = list
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| r.get("draft").and_then(Value::as_bool) != Some(true))
        .filter(|r| previews || r.get("prerelease").and_then(Value::as_bool) != Some(true))
        .filter_map(|r| {
            let tag = r.get("tag_name").and_then(Value::as_str)?;
            let version = tag.trim_start_matches(['v', 'V']).to_string();
            let assets: Vec<&Value> = r.get("assets").and_then(Value::as_array).into_iter().flatten().collect();
            let named = |word: &str| assets.iter().copied().find(|a| a.get("name").and_then(Value::as_str).is_some_and(|n| n.contains(word)));
            let asset = words.iter().find_map(|w| named(w));
            Some(Release {
                version,
                notes: r.get("body").and_then(Value::as_str).unwrap_or("").trim().to_string(),
                page: r.get("html_url").and_then(Value::as_str).unwrap_or("").to_string(),
                asset_url: asset.and_then(|a| a.get("browser_download_url")).and_then(Value::as_str).map(str::to_string),
                asset_name: asset.and_then(|a| a.get("name")).and_then(Value::as_str).map(str::to_string),
                size: asset.and_then(|a| a.get("size")).and_then(Value::as_u64).unwrap_or(0),
            })
        })
        .filter(|r| newer(&r.version, current))
        .max_by(|a, b| if newer(&a.version, &b.version) { std::cmp::Ordering::Greater } else { std::cmp::Ordering::Less });
    Ok(best)
}

// downloads the release's file for this computer and unpacks it, telling progress 0 to 1 as it goes
pub async fn download(http: &reqwest::Client, release: &Release, progress: impl Fn(f32)) -> Result<Prepared, String> {
    let url = release.asset_url.as_deref().ok_or("This update has no download for this computer yet.")?;
    let name = release.asset_name.clone().unwrap_or_else(|| "update.zip".into());
    let dir = std::env::temp_dir().join(format!("mochy-update-{}", release.version));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|_| "Couldn't make room for the update.".to_string())?;
    let file = dir.join(&name);
    let mut response = http
        .get(url)
        .header("User-Agent", "Mochy-Desktop")
        .timeout(Duration::from_secs(600))
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|_| "Couldn't download the update. Check your connection.".to_string())?;
    let total = response.content_length().unwrap_or(release.size).max(1);
    let mut bytes = Vec::with_capacity(total as usize);
    while let Some(chunk) = response.chunk().await.map_err(|_| "The download stopped partway. Try again.".to_string())? {
        bytes.extend_from_slice(&chunk);
        progress((bytes.len() as f32 / total as f32).min(1.0));
    }
    std::fs::write(&file, &bytes).map_err(|_| "Couldn't save the update.".to_string())?;
    let unpacked = dir.join("unpacked");
    std::fs::create_dir_all(&unpacked).map_err(|_| "Couldn't unpack the update.".to_string())?;
    let version = release.version.clone();
    let path = tokio::task::spawn_blocking(move || unpack(&file, &unpacked)).await.map_err(|_| "Couldn't unpack the update.".to_string())??;
    Ok(Prepared { version, path })
}

fn unpack(file: &Path, into: &Path) -> Result<PathBuf, String> {
    let name = file.file_name().and_then(|n| n.to_str()).unwrap_or("").to_lowercase();
    let ok = if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
        Command::new("tar").arg("-xzf").arg(file).arg("-C").arg(into).status().is_ok_and(|s| s.success())
    } else if cfg!(target_os = "macos") {
        Command::new("ditto").args(["-x", "-k"]).arg(file).arg(into).status().is_ok_and(|s| s.success())
    } else if cfg!(target_os = "windows") {
        let script = format!("Expand-Archive -Force -LiteralPath '{}' -DestinationPath '{}'", file.display(), into.display());
        let mut shell = hidden(Command::new("powershell"));
        shell.args(["-NoProfile", "-NonInteractive", "-Command", &script]).status().is_ok_and(|s| s.success())
    } else {
        Command::new("unzip").arg("-oq").arg(file).arg("-d").arg(into).status().is_ok_and(|s| s.success())
    };
    if !ok {
        return Err("Couldn't unpack the update.".into());
    }
    find_app(into).ok_or_else(|| "The update didn't have the app inside it.".into())
}

// the app inside what was unpacked, a .app bundle, an .exe or the mochy program file
fn find_app(dir: &Path) -> Option<PathBuf> {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).ok()?.flatten() {
            let p = entry.path();
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("").to_lowercase();
            if cfg!(target_os = "macos") && name.ends_with(".app") && p.is_dir() {
                return Some(p);
            }
            if p.is_dir() {
                stack.push(p);
                continue;
            }
            if cfg!(target_os = "windows") && name.ends_with(".exe") && name.contains("mochy") {
                return Some(p);
            }
            if cfg!(all(unix, not(target_os = "macos"))) && name.starts_with("mochy") && !name.contains('.') {
                return Some(p);
            }
        }
    }
    None
}

// puts the new app where the running one is and starts it once this one has closed, then the caller closes the app
pub fn install(prepared: &Prepared) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|_| "Couldn't find where Mochy is installed.".to_string())?;
    #[cfg(target_os = "macos")]
    {
        // inside Mochy.app/Contents/MacOS, while a bare program run from the terminal gets the new app shown in the finder instead
        let bundle = exe.ancestors().find(|p| p.extension().is_some_and(|e| e == "app")).map(Path::to_path_buf);
        let Some(bundle) = bundle else {
            let _ = Command::new("open").arg("-R").arg(&prepared.path).spawn();
            return Err("This copy of Mochy isn't an app bundle, so the new one is waiting in the Finder.".into());
        };
        let script = format!(
            "while kill -0 {pid} 2>/dev/null; do sleep 0.3; done; rm -rf \"{old}\" && mv \"{new}\" \"{old}\" && xattr -dr com.apple.quarantine \"{old}\" 2>/dev/null; open \"{old}\"",
            pid = std::process::id(),
            old = bundle.display(),
            new = prepared.path.display()
        );
        Command::new("/bin/sh").arg("-c").arg(script).spawn().map_err(|_| "Couldn't start the update.".to_string())?;
        Ok(())
    }
    #[cfg(target_os = "windows")]
    {
        // a running program can be renamed but not overwritten, so the old one steps aside first
        let old = exe.with_extension("old.exe");
        let _ = std::fs::remove_file(&old);
        std::fs::rename(&exe, &old).map_err(|_| "Couldn't replace Mochy. Try closing other copies first.".to_string())?;
        if std::fs::copy(&prepared.path, &exe).is_err() {
            let _ = std::fs::rename(&old, &exe);
            return Err("Couldn't put the new version in place.".into());
        }
        Command::new(&exe).arg("--wait-instance").spawn().map_err(|_| "The update is in place. Open Mochy again to use it.".to_string())?;
        Ok(())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        use std::os::unix::fs::PermissionsExt;
        // a deb, rpm or arch package puts mochy in /usr/bin, which belongs to the package manager and isn't ours to overwrite
        if exe.starts_with("/usr/bin") {
            return Err("Mochy was installed as a package, so grab the new one from the releases page and install it the same way.".into());
        }
        let next = exe.with_extension("new");
        std::fs::copy(&prepared.path, &next).map_err(|_| "Couldn't put the new version in place.".to_string())?;
        let _ = std::fs::set_permissions(&next, std::fs::Permissions::from_mode(0o755));
        std::fs::rename(&next, &exe).map_err(|_| "Couldn't replace Mochy. Check you can write to where it's installed.".to_string())?;
        Command::new(&exe).arg("--wait-instance").spawn().map_err(|_| "The update is in place. Open Mochy again to use it.".to_string())?;
        Ok(())
    }
}

// windows leaves the replaced program beside the new one, and it goes on the next start
pub fn tidy() {
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::fs::remove_file(exe.with_extension("old.exe"));
    }
}

#[cfg(target_os = "windows")]
fn hidden(mut command: Command) -> Command {
    use std::os::windows::process::CommandExt;
    command.creation_flags(0x0800_0000);
    command
}

#[cfg(not(target_os = "windows"))]
fn hidden(command: Command) -> Command {
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_by_number() {
        assert!(newer("1.0.1", "1.0.0"));
        assert!(newer("v1.10.0", "1.9.9"));
        assert!(newer("1.0.0.2", "1.0.0"));
        assert!(!newer("1.0.0", "1.0.0"));
        assert!(!newer("0.9", "1.0.0"));
    }
}
