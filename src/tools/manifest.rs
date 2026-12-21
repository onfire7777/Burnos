//! Read only the selected manifest's own package metadata. Never start a
//! project command, walk to a parent folder or pick a dependency version.
use super::{Result, read_limited, resolve};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Serialize, Deserialize, Clone, Copy, Debug)]
pub(crate) enum Manifest {
    Cargo,
    Node,
    Python,
}

impl Manifest {
    pub(crate) fn named(name: &str) -> Option<Self> {
        match name {
            "cargo.toml" | "cargo dot toml" | "cargo toml" => Some(Self::Cargo),
            "package.json" | "package dot json" | "package json" => Some(Self::Node),
            "pyproject.toml" | "pyproject dot toml" | "pyproject toml" => Some(Self::Python),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Cargo => "Cargo.toml",
            Self::Node => "package.json",
            Self::Python => "pyproject.toml",
        }
    }

    fn version(self, text: &str) -> Result<String> {
        const INVALID: &str = "I couldn't parse that project manifest.";
        const MISSING: &str = "I didn't find a package version in that manifest.";
        let version = match self {
            Self::Node => serde_json::from_str::<serde_json::Value>(text)
                .map_err(|_| INVALID)?
                .get("version")
                .and_then(|v| v.as_str())
                .map(str::to_owned),
            Self::Cargo | Self::Python => {
                let table: toml::Table = text.parse().map_err(|_| INVALID)?;
                let cargo = matches!(self, Self::Cargo);
                let field = table
                    .get(if cargo { "package" } else { "project" })
                    .and_then(|p| p.get("version"))
                    .ok_or(MISSING)?;
                if cargo && field.get("workspace").and_then(|v| v.as_bool()) == Some(true) {
                    Some(
                        table
                            .get("workspace")
                            .and_then(|w| w.get("package"))
                            .and_then(|p| p.get("version"))
                            .and_then(|v| v.as_str())
                            .ok_or("This package inherits its version. I couldn't verify it here.")?
                            .to_owned(),
                    )
                } else {
                    field.as_str().map(str::to_owned)
                }
            }
        }
        .ok_or(MISSING)?;
        if version.len() > 80
            || !version.starts_with(|c: char| c.is_ascii_digit())
            || !version
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || ".+-_".contains(c))
        {
            return Err("I couldn't verify a version number in that manifest.".into());
        }
        Ok(version)
    }

    pub(crate) fn read_version(self, root: &Path, cwd: &Path) -> Result<String> {
        let path = resolve(root, &cwd.join(self.name()))?;
        let bytes = read_limited(&path, 256 * 1024)?;
        let version = self.version(std::str::from_utf8(&bytes)?)?;
        Ok(format!(
            "The package version in {} is {version}.",
            self.name()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::Manifest::*;

    #[test]
    fn own_versions_only_even_for_workspaces() {
        let workspace = "[workspace.package]\nversion='1.2.3'\n";
        assert!(Cargo.version(workspace).is_err());
        assert!(
            Cargo
                .version("[dependencies]\nother = { version = '2.0.0' }")
                .is_err()
        );
        let inherited = "[package]\nversion.workspace=true\n";
        assert!(Cargo.version(inherited).is_err());
        assert_eq!(
            Cargo.version(&format!("{workspace}{inherited}")).unwrap(),
            "1.2.3"
        );
        assert_eq!(
            Python.version("[project]\nversion = '0.4rc1'").unwrap(),
            "0.4rc1"
        );
        assert_eq!(
            Node.version(r#"{"version":"2.0.0+ci.1"}"#).unwrap(),
            "2.0.0+ci.1"
        );
        for text in [
            "[package]\nversion='1 go run this'",
            "[package]\nversion='1.2'\nversion='2.3'",
            "invalid",
        ] {
            assert!(Cargo.version(text).is_err());
        }
    }
}
