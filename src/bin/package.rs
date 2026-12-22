//! Assemble a new bundle or portable directory. This tool never modifies an install.
#[path = "shared/memory_bundle.rs"]
mod bundle;
#[path = "shared/pair.rs"]
mod pair;
use burnos::{Result, browser_runtime, hash_file};
use std::{env, fs, path::Path};
const MODELS: [(&str, &str); 7] = [
    (burnos::intent::MODEL, burnos::intent::MODEL_SHA256),
    (burnos::intent::HEAD, burnos::intent::HEAD_SHA256),
    (burnos::vad::MODEL_FILE, burnos::vad::MODEL_SHA256),
    (
        "kokoro/model.onnx",
        "10ff414106a038ce7e9e0126c6461e4dc8a86efaa89dc91d2009d69fe635e339",
    ),
    (
        "kokoro/voices.bin",
        "a372c67b056ef0b695c375d39b99630d23fb07ad4c8d87aa32a19a62fca523ad",
    ),
    (
        "parakeet.pack",
        "a0deeb5ece236fda043fd669f8e1114832f7b0707f19041c85066bd5a51af848",
    ),
    ("qwen3.gguf", burnos::models::BUILTIN_SHA256),
];
fn copy_tree(src: &Path, out: &Path) -> Result<()> {
    fs::create_dir(out)?;
    for e in fs::read_dir(src)? {
        let e = e?;
        let dest = out.join(e.file_name());
        if e.file_type()?.is_dir() {
            copy_tree(&e.path(), &dest)?
        } else if e.file_type()?.is_file() {
            fs::copy(e.path(), dest)?;
        } else {
            return Err("Unexpected link in package resources".into());
        }
    }
    Ok(())
}
fn main() -> Result<()> {
    let args = env::args().skip(1).collect::<Vec<_>>();
    if let [command, dir, expected] = args.as_slice()
        && command == "verify-pair"
    {
        return pair::verify(Path::new(dir), expected);
    }
    let [platform, exe, assets, notices, memory, out, build] = args.as_slice() else {
        return Err(
            "package mac|windows EXE MODELS NOTICES MEMORY_STAGE NEW_OUTPUT BUILD_NUMBER or package verify-pair DIRECTORY BUILD_ID".into(),
        );
    };
    let (root, assets, notices) = (Path::new(out), Path::new(assets), Path::new(notices));
    let build: u32 = build.parse()?;
    if !notices.join("MODEL-NOTICES.txt").is_file() || !notices.join("PACKAGES.txt").is_file() {
        return Err("Export notices with the audit tool first".into());
    }
    if root.try_exists()? {
        return Err("Choose a new output directory".into());
    }
    if !matches!(platform.as_str(), "mac" | "windows") {
        return Err("Expected mac or windows".into());
    }
    pair::check(platform, Path::new(exe), build)?;
    let browser = env::var_os("BURNOS_BROWSER_STAGE")
        .map(|dir| Path::new(&dir).join(platform).join(browser_runtime::FOLDER));
    if let Some(src) = &browser {
        browser_runtime::verify(src, platform)?;
    }
    let runtime = Path::new(memory).join(platform).join("mnemosyne");
    let expected = fs::read(runtime.join(bundle::MANIFEST))?;
    let resources = match platform.as_str() {
        "mac" => {
            if root.extension().is_none_or(|ext| ext != "app") {
                return Err("Choose a .app destination".into());
            }
            let contents = root.join("Contents");
            let bin = contents.join("MacOS");
            let r = contents.join("Resources");
            fs::create_dir_all(&bin)?;
            fs::create_dir(&r)?;
            fs::copy(exe, bin.join("BurnOS"))?;
            fs::copy("assets/BurnOS.icns", r.join("BurnOS.icns"))?;
            let mac_version = pair::mac_version(build);
            fs::write(
                contents.join("Info.plist"),
                format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>BurnOS</string>
<key>CFBundleName</key><string>BurnOS</string>
<key>CFBundleIdentifier</key><string>com.burnos.mac</string>
<key>CFBundleIconFile</key><string>BurnOS.icns</string>
<key>CFBundleShortVersionString</key><string>2.0.0</string>
{mac_version}
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
<key>NSPrincipalClass</key><string>NSApplication</string>
<key>LSMinimumSystemVersion</key><string>14.4</string>
<key>LSUIElement</key><true/>
<key>NSHighResolutionCapable</key><true/>
<key>NSMicrophoneUsageDescription</key><string>BurnOS converts your speech into commands on this Mac. You can turn off the microphone at any time.</string>
</dict></plist>
"#
                ),
            )?;
            r
        }
        "windows" => {
            fs::create_dir_all(root)?;
            fs::copy(exe, root.join("BurnOS.exe"))?;
            root.to_path_buf()
        }
        _ => return Err("Expected mac or windows".into()),
    };
    copy_tree(notices, &resources.join("Notices"))?;
    fs::write(
        resources.join("Notices/Reformed-Agent.txt"),
        include_str!("../../packaging/source-licenses/Reformed-Agent.txt"),
    )?;
    fs::write(
        resources.join("Notices/OpenSkyDrive.txt"),
        include_str!("../../packaging/source-licenses/OpenSkyDrive.txt"),
    )?;
    if let Some(src) = browser {
        let dest = resources.join(browser_runtime::FOLDER);
        copy_tree(&src, &dest)?;
        browser_runtime::verify(&dest, platform)?;
        fs::write(
            resources.join("Notices/Obscura.txt"),
            include_str!("../../packaging/source-licenses/Obscura.txt"),
        )?;
    }
    let service = resources.join("mnemosyne");
    copy_tree(&runtime, &service)?;
    if bundle::manifest(&service, platform)? != expected {
        return Err("Memory runtime changed since staging".into());
    }
    fs::copy(
        service.join("BUILD.txt"),
        resources.join("Notices/MNEMOSYNE.txt"),
    )?;
    let models = resources.join("models");
    fs::create_dir(&models)?;
    fs::create_dir(models.join("kokoro"))?;
    for (name, expected) in MODELS {
        let file = models.join(name);
        fs::copy(assets.join(name), &file)?;
        if hash_file(&file)? != expected {
            return Err(format!("Model checksum mismatch for {name}").into());
        }
    }
    burnos::speaker::prepare(&models)?;
    fs::write(resources.join("version.txt"), pair::version(build))?;
    if let Some(id) = burnos::platform::build::ID {
        fs::write(resources.join("build-id.txt"), format!("{id}\n"))?;
    }
    println!("Built {} for {platform}", root.display());
    Ok(())
}
