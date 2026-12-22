//! Check the linked binaries themselves. Renaming a directory or replacing
//! version.txt must not turn a stale platform build into a matching pair.
use burnos::{
    Result, hash_bytes,
    platform::build::{self, Build},
};
use std::{fs, path::Path};

fn platform_matches(data: &[u8], platform: &str) -> bool {
    match platform {
        "mac" => data.starts_with(&[0xcf, 0xfa, 0xed, 0xfe, 0x0c, 0, 0, 1]),
        "windows" if data.starts_with(b"MZ") => {
            let Some(offset) = data.get(0x3c..0x40) else {
                return false;
            };
            let offset = u32::from_le_bytes(offset.try_into().unwrap()) as usize;
            data.get(offset..)
                .is_some_and(|pe| pe.starts_with(b"PE\0\0\x64\x86"))
        }
        _ => false,
    }
}

fn inspect<'a>(data: &'a [u8], platform: &str) -> Result<Option<Build<'a>>> {
    if !platform_matches(data, platform) {
        return Err(format!("Expected a {platform} executable for the release target").into());
    }
    let mut found = None;
    for (i, _) in data.iter().enumerate().filter(|&(_, b)| *b == b'B') {
        let tail = &data[i..];
        if !tail.starts_with(build::PREFIX.as_bytes()) {
            continue;
        }
        let Some(end) = tail.iter().take(64).position(|&b| b == b'!') else {
            continue;
        };
        let Some(id) = std::str::from_utf8(&tail[..=end])
            .ok()
            .and_then(Build::parse)
        else {
            continue;
        };
        if found.is_some_and(|first| first != id) {
            return Err("More than one build ID in the executable".into());
        }
        found = Some(id);
    }
    Ok(found)
}

pub(super) fn check(platform: &str, exe: &Path, number: u32) -> Result<()> {
    let binary = fs::read(exe)?;
    if build::ID.is_some() && build::current().is_none() {
        return Err("Invalid BURNOS_BUILD_ID. Use BurnOS2:NUMBER:REVISION!".into());
    }
    let id = inspect(&binary, platform)?;
    if id != build::current() || id.is_some_and(|id| id.number != number) {
        return Err("Package tool, executable and requested build must match".into());
    }
    Ok(())
}

pub(super) fn version(number: u32) -> String {
    format!("{} build {number}\n", env!("CARGO_PKG_VERSION"))
}

pub(super) fn mac_version(number: u32) -> String {
    format!("<key>CFBundleVersion</key><string>{number}</string>")
}

pub(super) fn verify(dir: &Path, expected: &str) -> Result<()> {
    let id = Build::parse(expected).ok_or("Expected BurnOS2:NUMBER:REVISION!")?;
    // Check the exact XML this packager emits, before or after code signing.
    let plist = fs::read_to_string(dir.join("BurnOS.app/Contents/Info.plist"))?;
    let key = "<key>CFBundleVersion</key>";
    if plist.matches(key).count() != 1 || !plist.contains(&mac_version(id.number)) {
        return Err("The Mac app bundle has a different build number".into());
    }
    let mut hashes = serde_json::Map::new();
    for (platform, binary, resources) in [
        (
            "mac",
            "BurnOS.app/Contents/MacOS/BurnOS",
            "BurnOS.app/Contents/Resources",
        ),
        (
            "windows",
            "BurnOS-Windows-x64/BurnOS.exe",
            "BurnOS-Windows-x64",
        ),
    ] {
        let data = fs::read(dir.join(binary))?;
        let root = dir.join(resources);
        if inspect(&data, platform)? != Some(id)
            || fs::read_to_string(root.join("version.txt"))? != version(id.number)
            || fs::read_to_string(root.join("build-id.txt"))? != format!("{expected}\n")
        {
            return Err(format!("{platform} executable or build metadata does not match").into());
        }
        hashes.insert(
            platform.into(),
            serde_json::json!({"file": binary, "sha256": hash_bytes(&data)}),
        );
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "version": env!("CARGO_PKG_VERSION"), "build": id.number, "revision": id.revision, "executables": hashes
        }))?
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    const ID: &str = "BurnOS2:20035:13579bdf2468ace013579bdf2468ace013579bdf!";
    fn binary(mac: bool) -> Vec<u8> {
        let mut data = vec![0; 96];
        if mac {
            data[..8].copy_from_slice(&[0xcf, 0xfa, 0xed, 0xfe, 0x0c, 0, 0, 1]);
        } else {
            data[..2].copy_from_slice(b"MZ");
            data[0x3c] = 72;
            data[72..78].copy_from_slice(b"PE\0\0\x64\x86");
        }
        data
    }
    #[test]
    fn wrong_target_missing_id_and_conflicting_ids_are_distinct() {
        for (mac, name, other) in [(true, "mac", "windows"), (false, "windows", "mac")] {
            let mut data = binary(mac);
            assert!(inspect(&data, other).is_err());
            assert!(inspect(&data, name).unwrap().is_none());
            data.extend_from_slice(ID.as_bytes());
            assert_eq!(inspect(&data, name).unwrap(), Build::parse(ID));
            data.extend_from_slice(ID.replace("20035", "20034").as_bytes());
            assert!(inspect(&data, name).is_err());
        }
        assert!(inspect(b"MZ", "windows").is_err());
    }

    #[test]
    fn unchanged_labels_do_not_hide_a_stale_windows_executable() -> Result<()> {
        let root = std::env::temp_dir().join(format!(
            "burnos-pair-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        fs::create_dir(&root)?;
        let mac = root.join("BurnOS.app/Contents");
        let win = root.join("BurnOS-Windows-x64");
        fs::create_dir_all(mac.join("MacOS"))?;
        fs::write(mac.join("Info.plist"), mac_version(20035))?;
        for (base, bin, is_mac) in [
            (mac.join("Resources"), mac.join("MacOS/BurnOS"), true),
            (win.clone(), win.join("BurnOS.exe"), false),
        ] {
            fs::create_dir(&base)?;
            fs::write(base.join("version.txt"), version(20035))?;
            fs::write(base.join("build-id.txt"), format!("{ID}\n"))?;
            let mut data = binary(is_mac);
            data.extend_from_slice(ID.as_bytes());
            fs::write(bin, data)?;
        }
        verify(&root, ID)?;
        fs::write(mac.join("Info.plist"), mac_version(20034))?;
        assert!(verify(&root, ID).is_err());
        fs::write(mac.join("Info.plist"), mac_version(20035))?;
        assert!(verify(&root, &ID.replace("20035", "20036")).is_err());
        let mut old = binary(false);
        old.extend_from_slice(ID.replace("13579b", "23579b").as_bytes());
        fs::write(win.join("BurnOS.exe"), old)?;
        assert!(verify(&root, ID).is_err());
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
