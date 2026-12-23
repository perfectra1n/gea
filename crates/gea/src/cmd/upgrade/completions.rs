//! Keeping installed shell completions in step with the binary.
//!
//! `install.sh` installs a completion script for the user's shell, generated from the version
//! it installed. After an upgrade that script describes the old command tree, so it is
//! regenerated from the **new** binary — the only thing that knows what the new tree is.
//!
//! Only files that already exist are touched. Somebody who declined completions
//! (`GEA_NO_COMPLETIONS=1`), or who loads them some other way, must not find a file they never
//! asked for; and the locations below are exactly the ones `install.sh` and `install.ps1`
//! write, so an existing file there is one of ours.
//!
//! Every failure here is a warning. The upgrade has already happened and worked; a stale
//! completion script is a nuisance, not a reason to report failure.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::guard::Host;

/// A completion file an installer put in place, and the shell to regenerate it for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    /// The argument to `gea completion`.
    pub shell: &'static str,
    pub path: PathBuf,
}

/// Where the installers write completions, whether or not anything is there.
///
/// Kept in step with `install.sh` (bash, zsh, fish) and `install.ps1` (PowerShell, beside the
/// executable) by hand. Both treat an empty `XDG_*` variable as unset, and [`Host`] has already
/// done the same.
fn locations(host: &Host, exe_dir: &Path) -> Vec<Installed> {
    let mut out = Vec::new();
    let data =
        host.xdg_data_home.clone().or_else(|| host.home.as_ref().map(|h| h.join(".local/share")));
    let config =
        host.xdg_config_home.clone().or_else(|| host.home.as_ref().map(|h| h.join(".config")));
    if let Some(data) = data {
        out.push(Installed { shell: "bash", path: data.join("bash-completion/completions/gea") });
        out.push(Installed { shell: "zsh", path: data.join("zsh/site-functions/_gea") });
    }
    if let Some(config) = config {
        out.push(Installed { shell: "fish", path: config.join("fish/completions/gea.fish") });
    }
    out.push(Installed { shell: "powershell", path: exe_dir.join("gea.completion.ps1") });
    out
}

/// The completion files that are actually installed.
pub fn installed(host: &Host, exe_dir: &Path) -> Vec<Installed> {
    locations(host, exe_dir).into_iter().filter(|c| c.path.is_file()).collect()
}

/// Regenerate each file from `binary`. One result per file, in order.
pub fn refresh(binary: &Path, files: &[Installed]) -> Vec<(Installed, Result<(), String>)> {
    files.iter().map(|f| (f.clone(), regenerate(binary, f))).collect()
}

fn regenerate(binary: &Path, file: &Installed) -> Result<(), String> {
    // The kind the installed script is, read from its marker: a `--static` one stays static.
    // A script that cannot be read gives no kind to keep: it is left as it is, and said.
    let installed = crate::cmd::completion::read_script(&file.path).ok_or_else(|| {
        "could not read the installed script, so it was left as it is; write it again with \
         `gea completion SHELL > FILE`"
            .to_owned()
    })?;
    let kind = crate::cmd::completion::kind_of(&installed);
    // A script changed by hand (a line added after gea's marker) is someone's own: left as it
    // is, and said.
    if crate::cmd::completion::edited(&installed) {
        // The command doctor names, from the one helper: `gea` when PATH has one, else this
        // binary by its path.
        let on_path = crate::cmd::doctor::find_on_path(
            std::env::var_os("PATH"),
            std::env::var("PATHEXT").ok(),
        );
        let program = crate::cmd::doctor::script_program(Some(binary), on_path.as_deref());
        let command =
            crate::cmd::doctor::write_script(&program, file.shell, Some(&installed), &file.path);
        return Err(format!(
            "it was changed after gea wrote it, so it was left as it is; to bring it up to date, \
             write it again with `{command}` and add your lines back"
        ));
    }
    let output = Command::new(binary)
        .args(crate::cmd::completion::regenerate_args(file.shell, kind))
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|e| format!("could not run the new binary: {e}"))?;
    // Checked before the file is opened: a failed generation must not truncate a script that
    // was working.
    if !output.status.success() || output.stdout.is_empty() {
        return Err(format!(
            "`gea completion {}` produced no script ({})",
            file.shell, output.status
        ));
    }
    // Written through, not renamed over: a completion file that is a symlink into somebody's
    // dotfiles should stay one.
    std::fs::write(&file.path, &output.stdout).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(root: &Path) -> Host {
        Host { home: Some(root.to_path_buf()), ..Host::default() }
    }

    #[test]
    fn the_locations_are_the_ones_the_installers_write() {
        let h = Host { home: Some(PathBuf::from("/home/u")), ..Host::default() };
        let paths: Vec<(&str, PathBuf)> = locations(&h, Path::new("/home/u/.local/bin"))
            .into_iter()
            .map(|c| (c.shell, c.path))
            .collect();
        assert_eq!(
            paths,
            [
                ("bash", PathBuf::from("/home/u/.local/share/bash-completion/completions/gea")),
                ("zsh", PathBuf::from("/home/u/.local/share/zsh/site-functions/_gea")),
                ("fish", PathBuf::from("/home/u/.config/fish/completions/gea.fish")),
                ("powershell", PathBuf::from("/home/u/.local/bin/gea.completion.ps1")),
            ]
        );

        // XDG overrides, as in `${XDG_DATA_HOME:-$HOME/.local/share}`.
        let h = Host {
            home: Some(PathBuf::from("/home/u")),
            xdg_data_home: Some(PathBuf::from("/data")),
            xdg_config_home: Some(PathBuf::from("/cfg")),
            ..Host::default()
        };
        let paths: Vec<PathBuf> =
            locations(&h, Path::new("/b")).into_iter().map(|c| c.path).collect();
        assert_eq!(paths[0], PathBuf::from("/data/bash-completion/completions/gea"));
        assert_eq!(paths[2], PathBuf::from("/cfg/fish/completions/gea.fish"));
    }

    #[cfg(unix)]
    fn fake_binary(dir: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("new-gea");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// Bug this prevents: an upgrade scattering completion files for shells the user does not
    /// use. Only the fish file exists here, so only the fish file may exist afterwards.
    #[test]
    #[cfg(unix)]
    fn only_completion_files_that_already_exist_are_refreshed() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let fish = root.join(".config/fish/completions/gea.fish");
        std::fs::create_dir_all(fish.parent().unwrap()).unwrap();
        std::fs::write(&fish, "# old fish completions").unwrap();
        // The bash directory exists, as it would on most machines, but holds no gea file.
        std::fs::create_dir_all(root.join(".local/share/bash-completion/completions")).unwrap();

        let bin = fake_binary(root, r##"[ "$1" = completion ] && echo "# new $2 completions""##);
        let found = installed(&host(root), root);
        assert_eq!(found, [Installed { shell: "fish", path: fish.clone() }]);

        let results = refresh(&bin, &found);
        assert!(results.iter().all(|(_, r)| r.is_ok()), "{results:?}");
        assert_eq!(std::fs::read_to_string(&fish).unwrap(), "# new fish completions\n");
        assert!(!root.join(".local/share/bash-completion/completions/gea").exists());
        assert!(!root.join(".local/share/zsh").exists());
        assert!(!root.join("gea.completion.ps1").exists());
    }

    /// Bug this prevents: a `--static` script someone chose replaced by the dynamic one on
    /// upgrade. The new binary is asked for the kind the installed script's marker names.
    #[test]
    #[cfg(unix)]
    fn a_static_script_is_regenerated_static() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let fish = root.join(".config/fish/completions/gea.fish");
        std::fs::create_dir_all(fish.parent().unwrap()).unwrap();
        std::fs::write(&fish, "complete -c gea\n# gea 0.0.1 static completion\n").unwrap();
        let bin = fake_binary(root, r##"echo "# args: $*""##);
        let results = refresh(&bin, &installed(&host(root), root));
        assert!(results.iter().all(|(_, r)| r.is_ok()), "{results:?}");
        assert_eq!(std::fs::read_to_string(&fish).unwrap(), "# args: completion fish --static\n");
        // One with no marker was written by a gea that wrote only static scripts: static too.
        std::fs::write(&fish, "old\n").unwrap();
        refresh(&bin, &installed(&host(root), root));
        assert_eq!(std::fs::read_to_string(&fish).unwrap(), "# args: completion fish --static\n");
        // A dynamic one stays dynamic.
        std::fs::write(&fish, "x\n# gea 0.0.1 dynamic completion\n").unwrap();
        refresh(&bin, &installed(&host(root), root));
        assert_eq!(std::fs::read_to_string(&fish).unwrap(), "# args: completion fish\n");
    }

    /// Bug this prevents: a completion script someone added a line to (an alias's completion,
    /// a `source` after it) taken for an old static one, because its marker was no longer the
    /// last line, and overwritten on upgrade, losing the line. A script with gea's marker that
    /// does not end with it was changed by hand: it is left as it is, and said.
    #[test]
    #[cfg(unix)]
    fn a_script_someone_added_to_is_left_and_said() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let fish = root.join(".config/fish/completions/gea.fish");
        std::fs::create_dir_all(fish.parent().unwrap()).unwrap();
        let edited = "complete -c gea\n# gea 0.0.1 dynamic completion\ncomplete -c g -w gea\n";
        std::fs::write(&fish, edited).unwrap();
        let bin = fake_binary(root, r##"echo "# args: $*""##);
        let results = refresh(&bin, &installed(&host(root), root));
        assert!(results[0].1.as_ref().is_err_and(|e| e.contains("changed")), "{results:?}");
        assert_eq!(std::fs::read_to_string(&fish).unwrap(), edited);
    }

    /// Bug this prevents: an edited `--static` script told to be written again with plain
    /// `gea completion fish`, which writes the dynamic kind.
    #[test]
    fn an_edited_static_script_is_told_to_use_static() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let fish = root.join(".config/fish/completions/gea.fish");
        std::fs::create_dir_all(fish.parent().unwrap()).unwrap();
        let edited = "complete -c gea\n# gea 0.0.1 static completion\ncomplete -c g -w gea\n";
        std::fs::write(&fish, edited).unwrap();
        let bin = fake_binary(root, r##"echo "# args: $*""##);
        let results = refresh(&bin, &installed(&host(root), root));
        let said = results[0].1.as_ref().expect_err("left");
        assert!(said.contains("gea completion fish --static"), "{said}");
    }

    /// Bug this prevents: the command gea upgrade names for writing an edited script again
    /// differing from doctor's, a POSIX `> FILE` even for a PowerShell script (whose `>` writes
    /// UTF-16 in PowerShell 5.1). Both are built by the one helper: PowerShell's own quoting and
    /// `Set-Content` for a PowerShell script, the file named.
    #[test]
    fn an_edited_powershell_script_is_told_doctors_command() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let ps1 = root.join("gea.completion.ps1");
        std::fs::write(&ps1, "x\n# gea 0.0.1 dynamic completion\nmine\n").unwrap();
        let bin = fake_binary(root, r##"echo "# args: $*""##);
        let results = refresh(&bin, &installed(&host(root), root));
        let said = results
            .iter()
            .find(|(f, _)| f.shell == "powershell")
            .map(|(_, r)| r.clone().expect_err("left"))
            .expect("the PowerShell script");
        // -LiteralPath: a path with `[` or `*` in it names that file, not a pattern.
        assert!(said.contains("completion powershell | Set-Content -LiteralPath '"), "{said}");
        assert!(said.contains(&ps1.to_string_lossy().into_owned()), "{said}");
    }

    /// A script that cannot be read (not UTF-8 or UTF-16) is left as it is, and said: its kind
    /// cannot be told, so writing either would be a guess.
    #[test]
    #[cfg(unix)]
    fn an_unreadable_script_is_left_and_said() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let fish = root.join(".config/fish/completions/gea.fish");
        std::fs::create_dir_all(fish.parent().unwrap()).unwrap();
        std::fs::write(&fish, [0xC3, 0x28, 0xFF]).unwrap();
        let bin = fake_binary(root, r##"echo "# args: $*""##);
        let results = refresh(&bin, &installed(&host(root), root));
        assert!(results[0].1.as_ref().is_err_and(|e| e.contains("could not read")), "{results:?}");
        assert_eq!(std::fs::read(&fish).unwrap(), [0xC3, 0x28, 0xFF]);
    }

    /// Bug this prevents: a new binary whose `completion` fails emptying a script that worked.
    #[test]
    #[cfg(unix)]
    fn a_failed_generation_reports_itself_and_leaves_the_old_script() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let fish = root.join(".config/fish/completions/gea.fish");
        std::fs::create_dir_all(fish.parent().unwrap()).unwrap();
        std::fs::write(&fish, "# old").unwrap();

        for body in ["exit 1", "true"] {
            let bin = fake_binary(root, body);
            let results = refresh(&bin, &installed(&host(root), root));
            assert_eq!(results.len(), 1);
            assert!(results[0].1.is_err(), "{body}: {results:?}");
            assert_eq!(std::fs::read_to_string(&fish).unwrap(), "# old", "{body}");
        }
    }
}
