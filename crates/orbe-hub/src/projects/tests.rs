use std::fs;

use orbe_core::delegation::Project as Registered;

use super::*;

fn worktree(path: &Path, repo: &str, main: bool, title: &str) -> Worktree {
    Worktree {
        project: Registered::new(path.to_str().unwrap(), "instance").unwrap(),
        repo: Some(repo.into()),
        title: Some(title.into()),
        main,
    }
}

fn names(projects: &Projects) -> Vec<&str> {
    projects.all().iter().map(|p| p.name.as_str()).collect()
}

#[test]
fn projects_are_named_like_people_say_them() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let folder = |name: &str| {
        let path = home.join(name);
        fs::create_dir_all(&path).unwrap();
        path
    };
    let (atlas, fix, notes) = (folder("atlas"), folder("trees/fix"), folder("my-notes"));
    let (core, other) = (folder("work/core"), folder("play/core"));
    let open = [
        worktree(&home, "home", true, "~"),
        worktree(&atlas, "atlas", true, "main"),
        worktree(&fix, "atlas", false, "Fix the audio"),
        worktree(&notes, "notes", true, "my-notes"),
        worktree(&core, "core", true, "core"),
        worktree(&other, "other", true, "core"),
    ];

    let mut projects = Projects::new(&notes, &home);
    assert_eq!(names(&projects), ["my-notes"]);
    projects.update(&open);
    let (core, other) = (core.to_str().unwrap(), other.to_str().unwrap());
    assert_eq!(
        names(&projects),
        ["atlas", "atlas/fix", "my-notes", core, other]
    );
    let find = |projects: &Projects, name: &str| projects.find(name).map(|found| found.path);
    for (said, path) in [
        ("Atlas", &atlas),
        ("Àtlâs", &atlas),
        ("fix", &fix),
        ("fix the audio", &fix),
        ("My notes", &notes),
    ] {
        assert_eq!(find(&projects, said).unwrap(), *path, "{said}");
    }
    assert!(matches!(projects.find("core"), Err(Error::Ambiguous(_))));
    assert_eq!(find(&projects, core).unwrap(), Path::new(core));
    for unknown in ["", "~", "main", "autre"] {
        assert!(
            matches!(projects.find(unknown), Err(Error::NoProject(_))),
            "{unknown}"
        );
    }

    // Orbe runs in the extra worktree, so the bare name means that one.
    let mut projects = Projects::new(&fix, &home);
    projects.update(&open);
    assert_eq!(names(&projects)[..2], ["atlas/main", "atlas"]);
    assert_eq!(find(&projects, "atlas").unwrap(), fix);
    assert_eq!(find(&projects, "atlas main").unwrap(), atlas);

    // A project closed in Orca stays while it is the current one.
    let chosen = projects.find("my notes").unwrap();
    projects.choose(&chosen);
    projects.update(&open[..3]);
    assert_eq!(projects.current(), chosen);
    assert_eq!(names(&projects), ["atlas/main", "atlas", "my-notes"]);

    fs::remove_dir(&atlas).unwrap();
    assert!(matches!(
        projects.find("atlas main"),
        Err(Error::NoProject(_))
    ));
}
