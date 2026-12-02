//! Les liens que McpHub pose chez les outils : un lien symbolique sous macOS et Linux, une
//! jonction de dossier sous Windows.
//!
//! Sous Windows, un lien symbolique demande les droits d'administrateur ou le mode
//! développeur ; une jonction (point d'analyse NTFS de type « mount point ») se crée sans
//! droit particulier, mais ne vaut que pour un dossier, sur un disque local NTFS. Un fichier
//! n'y est donc jamais lié (`FILE_LINKS`) : `sync.rs` en écrit une copie générée.
//!
//! Ce que la bibliothèque standard fait d'une jonction, lu dans son code
//! (`library/std/src/sys/fs/windows.rs`, Rust 1.100) :
//! - `symlink_metadata().file_type().is_symlink()` est vrai : il l'est pour tout point
//!   d'analyse dont l'étiquette a le bit « name surrogate », ce qui est le cas de
//!   `IO_REPARSE_TAG_MOUNT_POINT`. `is_dir()` y est alors faux, comme pour un lien symbolique ;
//! - `read_link` rend la cible d'une jonction (`IO_REPARSE_TAG_MOUNT_POINT` y est traité comme
//!   `IO_REPARSE_TAG_SYMLINK`), sans le préfixe interne `\??\` ;
//! - `remove_dir` appelle `RemoveDirectoryW`, qui retire la jonction et laisse la cible et son
//!   contenu ; `remove_file` appelle `DeleteFileW`, que la documentation de Win32 réserve aux
//!   fichiers (le refus d'une jonction n'est pas dans le code de la bibliothèque : le test
//!   `sous_windows_le_lien_est_une_jonction` le constate) ;
//! - créer une jonction n'y est pas stable (`std::os::windows::fs::junction_point`, suivi
//!   rust-lang/rust#121709) : la crate `junction` le fait.
//!
//! Tout le code qui demande « est-ce un lien, et vers quoi ? » avec ces fonctions vaut donc
//! pour une jonction sans cas particulier. Seuls la pose et le retrait diffèrent, ici.

use std::io;
use std::path::Path;

/// Un fichier peut-il être lié ? Non sous Windows, où une jonction ne désigne qu'un dossier.
pub(super) const FILE_LINKS: bool = cfg!(unix);

/// `path` est-il un lien (lien symbolique ou jonction), qu'il mène quelque part ou non ?
pub(super) fn is_link(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|meta| meta.file_type().is_symlink())
        .unwrap_or(false)
}

/// Pose à `link` un lien vers `target`.
#[cfg(unix)]
pub(super) fn create(target: &Path, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

/// Pose à `link` une jonction vers le dossier `target`. Une erreur, et rien d'écrit, quand
/// `target` n'est pas un dossier, quand l'un des deux est sur un partage réseau, ou quand le
/// disque de `link` ne sait pas tenir une jonction (autre chose que NTFS).
#[cfg(windows)]
pub(super) fn create(target: &Path, link: &Path) -> io::Result<()> {
    let real = junction_target(target, link)?;
    if std::fs::symlink_metadata(link).is_ok() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} already exists", link.display()),
        ));
    }
    if let Err(e) = junction::create(target, link) {
        // `junction::create` crée d'abord un dossier vide, puis en fait une jonction : après
        // un échec de la seconde étape, ce dossier ne doit pas rester (le nom était libre
        // juste avant). `remove_dir` ne retire qu'un dossier vide ou un lien, jamais un contenu.
        let _ = std::fs::remove_dir(link);
        return Err(io::Error::new(
            e.kind(),
            format!(
                "cannot create a folder junction: {} (a junction needs a local NTFS disk)",
                e
            ),
        ));
    }
    // Une jonction s'écrit sans que sa cible soit vérifiée : elle n'est gardée que si elle
    // mène bien au dossier voulu.
    if std::fs::canonicalize(link).is_ok_and(|reached| reached == real) {
        return Ok(());
    }
    let _ = std::fs::remove_dir(link);
    Err(io::Error::other(format!(
        "the folder junction does not lead to {} (a junction needs a local NTFS disk)",
        target.display()
    )))
}

#[cfg(not(any(unix, windows)))]
pub(super) fn create(_target: &Path, _link: &Path) -> io::Result<()> {
    Err(io::Error::other(
        "links are only created on macOS, Linux and Windows",
    ))
}

/// Le dossier où mène vraiment `target`, après avoir vérifié qu'une jonction posée à `link`
/// peut y mener. Rien n'est écrit.
#[cfg(windows)]
fn junction_target(target: &Path, link: &Path) -> io::Result<std::path::PathBuf> {
    let real = std::fs::canonicalize(target)?;
    if !real.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{} is not a folder: on Windows only a folder can be linked",
                target.display()
            ),
        ));
    }
    // Le dossier qui reçoit le lien existe déjà : `canonicalize` rend le partage derrière une
    // lettre de lecteur réseau.
    let holder = link
        .parent()
        .and_then(|dir| std::fs::canonicalize(dir).ok());
    for path in [Some(&real), holder.as_ref()].into_iter().flatten() {
        if on_network(path) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "{} is on a network share (a junction needs a local NTFS disk)",
                    path.display()
                ),
            ));
        }
    }
    Ok(real)
}

/// `path`, déjà résolu par `canonicalize`, est-il sur un partage réseau ?
#[cfg(windows)]
fn on_network(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    matches!(
        path.components().next(),
        Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), Prefix::UNC(..) | Prefix::VerbatimUNC(..))
    )
}

/// Retire le lien `link`, jamais ce vers quoi il mène. Une erreur, et rien de retiré, quand
/// `link` n'est pas un lien.
pub(super) fn remove(link: &Path) -> io::Result<()> {
    let kind = std::fs::symlink_metadata(link)?.file_type();
    if !kind.is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a link", link.display()),
        ));
    }
    remove_checked(link, kind)
}

#[cfg(not(windows))]
fn remove_checked(link: &Path, _kind: std::fs::FileType) -> io::Result<()> {
    std::fs::remove_file(link)
}

/// Une jonction et un lien symbolique de dossier sont des dossiers pour Windows : ils se
/// retirent par `remove_dir`, qui n'est pas récursif et laisse donc la cible entière.
#[cfg(windows)]
fn remove_checked(link: &Path, kind: std::fs::FileType) -> io::Result<()> {
    use std::os::windows::fs::FileTypeExt;
    if kind.is_symlink_dir() {
        std::fs::remove_dir(link)
    } else {
        std::fs::remove_file(link)
    }
}

/// Fait mener le lien `link` à `target`. `tmp` : un nom libre dans le même dossier. Sous
/// macOS et Linux, le lien ne manque à aucun instant (nouveau lien renommé sur l'ancien).
#[cfg(not(windows))]
pub(super) fn replace(target: &Path, link: &Path, tmp: &Path) -> io::Result<()> {
    let _ = std::fs::remove_file(tmp);
    let moved = create(target, tmp).and_then(|()| std::fs::rename(tmp, link));
    if moved.is_err() {
        let _ = std::fs::remove_file(tmp);
    }
    moved
}

/// Sous Windows, un dossier ne se renomme pas sur un dossier existant : la jonction est
/// retirée puis reposée, après avoir vérifié que la nouvelle cible peut être liée. Si la pose
/// échoue ensuite, le lien manque et la synchronisation suivante le remet.
#[cfg(windows)]
pub(super) fn replace(target: &Path, link: &Path, _tmp: &Path) -> io::Result<()> {
    junction_target(target, link)?;
    remove(link)?;
    create(target, link)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Dir {
            let dir =
                std::env::temp_dir().join(format!("mcphub-link-{}-{}", name, std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Dir(dir)
        }

        /// Un dossier de skill avec un fichier et un sous-dossier.
        fn skill(&self, name: &str) -> PathBuf {
            let dir = self.0.join(name);
            std::fs::create_dir_all(dir.join("references")).unwrap();
            std::fs::write(dir.join("SKILL.md"), format!("# {}\n", name)).unwrap();
            std::fs::write(dir.join("references/notes.md"), "notes\n").unwrap();
            dir
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            // Les liens d'abord : rien de ce qu'ils désignent n'est alors parcouru.
            for entry in std::fs::read_dir(&self.0).into_iter().flatten().flatten() {
                if is_link(&entry.path()) {
                    let _ = remove(&entry.path());
                }
            }
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn same(a: &Path, b: &Path) -> bool {
        a.canonicalize().unwrap() == b.canonicalize().unwrap()
    }

    #[test]
    fn un_lien_pose_se_relit_et_mene_au_dossier() {
        let dir = Dir::new("create");
        let target = dir.skill("review");
        let link = dir.0.join("linked");
        assert!(!is_link(&link));
        create(&target, &link).unwrap();
        assert!(is_link(&link));
        assert!(!is_link(&target));
        let written = std::fs::read_link(&link).unwrap();
        assert!(same(&written, &target), "{}", written.display());
        assert_eq!(
            std::fs::read_to_string(link.join("SKILL.md")).unwrap(),
            "# review\n"
        );
        // Un lien n'est pas un dossier pour `symlink_metadata` : aucun parcours n'y entre.
        assert!(!std::fs::symlink_metadata(&link).unwrap().is_dir());
        assert!(std::fs::metadata(&link).unwrap().is_dir());
    }

    #[test]
    fn un_lien_vers_un_autre_dossier_est_reconnu_comme_tel() {
        let dir = Dir::new("changed");
        let wanted = dir.skill("wanted");
        let other = dir.skill("other");
        let link = dir.0.join("linked");
        create(&other, &link).unwrap();
        let written = std::fs::read_link(&link).unwrap();
        assert!(same(&written, &other));
        assert!(!same(&written, &wanted));
        assert!(!same(&link, &wanted));
    }

    #[test]
    fn retirer_un_lien_laisse_le_dossier_et_son_contenu() {
        let dir = Dir::new("remove");
        let target = dir.skill("review");
        let link = dir.0.join("linked");
        create(&target, &link).unwrap();
        remove(&link).unwrap();
        assert!(
            std::fs::symlink_metadata(&link).is_err(),
            "le lien est parti"
        );
        assert_eq!(
            std::fs::read_to_string(target.join("SKILL.md")).unwrap(),
            "# review\n"
        );
        assert_eq!(
            std::fs::read_to_string(target.join("references/notes.md")).unwrap(),
            "notes\n"
        );
    }

    #[test]
    fn un_vrai_dossier_n_est_jamais_retire() {
        let dir = Dir::new("real");
        let target = dir.skill("review");
        let error = remove(&target).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(target.join("SKILL.md").is_file());
        let file = target.join("SKILL.md");
        assert_eq!(
            remove(&file).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert!(file.is_file());
        assert!(remove(&dir.0.join("missing")).is_err());
    }

    #[test]
    fn un_nom_pris_n_est_pas_ecrase() {
        let dir = Dir::new("taken");
        let target = dir.skill("review");
        let taken = dir.skill("mine");
        assert!(create(&target, &taken).is_err());
        assert!(!is_link(&taken));
        assert_eq!(
            std::fs::read_to_string(taken.join("SKILL.md")).unwrap(),
            "# mine\n"
        );
    }

    #[test]
    fn un_lien_change_de_cible_sans_toucher_aux_dossiers() {
        let dir = Dir::new("replace");
        let old = dir.skill("old");
        let new = dir.skill("new");
        let link = dir.0.join("linked");
        create(&old, &link).unwrap();
        replace(&new, &link, &dir.0.join("linked.tmp")).unwrap();
        assert!(same(&std::fs::read_link(&link).unwrap(), &new));
        assert!(std::fs::symlink_metadata(dir.0.join("linked.tmp")).is_err());
        assert_eq!(
            std::fs::read_to_string(old.join("SKILL.md")).unwrap(),
            "# old\n"
        );
        assert_eq!(
            std::fs::read_to_string(link.join("SKILL.md")).unwrap(),
            "# new\n"
        );
    }

    #[cfg(windows)]
    #[test]
    fn sous_windows_le_lien_est_une_jonction() {
        use std::os::windows::fs::FileTypeExt;
        let dir = Dir::new("junction");
        // Espace, apostrophe, esperluette, pour cent et lettres accentuées dans les noms.
        let target = dir.skill("revue d'été & 100% sûre");
        let link = dir.0.join("lien d'été & 100% sûr");
        create(&target, &link).unwrap();
        assert!(junction::exists(&link).unwrap());
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink_dir());
        // La cible écrite est celle demandée, sans préfixe `\??\` ni `\\?\`.
        assert_eq!(std::fs::read_link(&link).unwrap(), target);
        assert_eq!(junction::get_target(&link).unwrap(), target);
        // `remove_file` refuse une jonction : c'est `remove` qui sait la retirer.
        assert!(std::fs::remove_file(&link).is_err());
        assert!(is_link(&link));
        remove(&link).unwrap();
        assert!(std::fs::symlink_metadata(&link).is_err());
        assert!(target.join("references/notes.md").is_file());
    }

    #[cfg(windows)]
    #[test]
    fn sous_windows_un_fichier_n_est_pas_lie_et_rien_n_est_ecrit() {
        let dir = Dir::new("file");
        let target = dir.skill("review").join("SKILL.md");
        let link = dir.0.join("linked.md");
        let error = create(&target, &link).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("only a folder can be linked"));
        assert!(std::fs::symlink_metadata(&link).is_err());
        // Une cible absente : erreur, et rien d'écrit non plus.
        let link = dir.0.join("nowhere");
        assert!(create(&dir.0.join("missing"), &link).is_err());
        assert!(std::fs::symlink_metadata(&link).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn sous_windows_un_partage_reseau_est_reconnu() {
        assert!(on_network(Path::new(r"\\?\UNC\server\share\skills")));
        assert!(on_network(Path::new(r"\\server\share\skills")));
        assert!(!on_network(Path::new(r"\\?\C:\Users\me\skills")));
        assert!(!on_network(Path::new(r"C:\Users\me\skills")));
    }
}
