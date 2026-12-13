//! One-line commands that install PVNC on another computer (shown in the start window,
//! the README and the website). The scripts live in `site/` and are served by GitHub Pages.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetOs {
    Windows,
    MacOs,
    Linux,
}

impl TargetOs {
    pub const ALL: [Self; 3] = [Self::Windows, Self::MacOs, Self::Linux];

    pub fn label(self) -> &'static str {
        match self {
            Self::Windows => "Windows",
            Self::MacOs => "macOS",
            Self::Linux => "Linux",
        }
    }

    /// Where to paste the command.
    pub fn shell(self) -> &'static str {
        match self {
            Self::Windows => "PowerShell (Start menu › “PowerShell”)",
            Self::MacOs => "Terminal (Applications › Utilities › Terminal)",
            Self::Linux => "Terminal",
        }
    }
}

const SITE: &str = "https://seppel4201.github.io/pvnc";

/// The command for `os`. With `share`, that computer shares itself after every login.
pub fn command(os: TargetOs, share: bool) -> String {
    match (os, share) {
        (TargetOs::Windows, false) => format!("irm {SITE}/install.ps1 | iex"),
        (TargetOs::Windows, true) => format!("$env:PVNC_SHARE=1; irm {SITE}/install.ps1 | iex"),
        (_, false) => format!("curl -fsSL {SITE}/install.sh | sh"),
        (_, true) => format!("curl -fsSL {SITE}/install.sh | sh -s -- --share"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_point_at_the_scripts_in_site() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../site");
        for os in TargetOs::ALL {
            for share in [false, true] {
                let c = command(os, share);
                let script = c
                    .split_whitespace()
                    .find(|w| w.starts_with(SITE))
                    .and_then(|u| u.strip_prefix(&format!("{SITE}/")))
                    .unwrap();
                assert!(root.join(script).exists(), "{script} is missing in site/");
                assert_eq!(c.contains("SHARE") || c.contains("--share"), share);
            }
        }
    }
}
