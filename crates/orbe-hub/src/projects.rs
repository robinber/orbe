//! The folders agents can work in, with names short enough to say.

use std::path::{Path, PathBuf};

use orbe_orca::Worktree;

use crate::Error;

/// A folder agents can work in.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Project {
    /// Short name, unique among the known projects.
    pub name: String,
    /// What Orca calls an extra worktree of the same repository.
    pub title: Option<String>,
    /// The folder itself.
    pub path: PathBuf,
}

pub(crate) struct Projects {
    launch: PathBuf,
    home: PathBuf,
    known: Vec<Project>,
    current: PathBuf,
}

impl Projects {
    pub(crate) fn new(launch: &Path, home: &Path) -> Self {
        Self {
            launch: launch.to_owned(),
            home: home.to_owned(),
            known: list(&[], launch, home),
            current: launch.to_owned(),
        }
    }

    /// Replace the list with what Orca has open now. The current project stays in it.
    pub(crate) fn update(&mut self, worktrees: &[Worktree]) {
        let current = self.current();
        self.known = list(worktrees, &self.launch, &self.home);
        if !self.known.iter().any(|known| known.path == current.path) {
            self.known.push(current);
        }
    }

    pub(crate) fn all(&self) -> &[Project] {
        &self.known
    }

    pub(crate) fn current(&self) -> Project {
        let current = self.known.iter().find(|known| known.path == self.current);
        current.cloned().unwrap_or_else(|| Project {
            name: folder(&self.current),
            title: None,
            path: self.current.clone(),
        })
    }

    pub(crate) fn choose(&mut self, project: &Project) {
        self.current.clone_from(&project.path);
    }

    /// Match a full name first, then the folder or title of a single project.
    pub(crate) fn find(&self, wanted: &str) -> Result<Project, Error> {
        let key = plain(wanted);
        let same = |text: &str| plain(text) == key;
        let named: Vec<_> = self
            .known
            .iter()
            .filter(|known| same(&known.name))
            .collect();
        let found = if key.is_empty() || !named.is_empty() {
            named
        } else {
            let close = |known: &&Project| {
                same(&folder(&known.path)) || known.title.as_deref().is_some_and(same)
            };
            self.known.iter().filter(close).collect()
        };
        match found[..] {
            [] => Err(Error::NoProject(wanted.to_owned())),
            // Codex and Orca compare exact paths, and the folder may be gone.
            [known] => match known.path.canonicalize() {
                Ok(path) if path.is_dir() => Ok(Project {
                    path,
                    ..known.clone()
                }),
                _ => Err(Error::NoProject(wanted.to_owned())),
            },
            _ => {
                let choices: Vec<_> = found.iter().map(|known| known.name.as_str()).collect();
                Err(Error::Ambiguous(choices.join(", ")))
            }
        }
    }
}

fn folder(path: &Path) -> String {
    let name = path.file_name().unwrap_or(path.as_os_str());
    name.to_string_lossy().into_owned()
}

// Speech recognition decides on case, spaces, hyphens and French accents.
fn plain(text: &str) -> String {
    let letters = text.chars().filter(|c| c.is_alphanumeric());
    let lower = letters.flat_map(char::to_lowercase);
    lower
        .map(|c| match c {
            'à' | 'â' | 'ä' => 'a',
            'ç' => 'c',
            'é' | 'è' | 'ê' | 'ë' => 'e',
            'î' | 'ï' => 'i',
            'ô' | 'ö' => 'o',
            'ù' | 'û' | 'ü' => 'u',
            c => c,
        })
        .collect()
}

// One worktree per repository takes its plain name. That is the launch folder when
// it belongs to the repository, so that naming the project never leaves it.
fn list(worktrees: &[Worktree], launch: &Path, home: &Path) -> Vec<Project> {
    let path = |worktree: &Worktree| {
        let path = Path::new(worktree.project.path());
        path.canonicalize().unwrap_or_else(|_| path.to_owned())
    };
    let same_repo = |a: &Worktree, b: &Worktree| a.repo.is_some() && a.repo == b.repo;
    let mut known = Vec::new();
    for worktree in worktrees {
        let here = path(worktree);
        // Agents would see every private file.
        if here == home && here != launch {
            continue;
        }
        let siblings = || worktrees.iter().filter(|other| same_repo(worktree, other));
        let launched = siblings().any(|other| path(other) == launch);
        let main = siblings().find(|other| other.main);
        let repo = main.map_or_else(|| folder(&here), |main| folder(&path(main)));
        let leads = if launched {
            here == launch
        } else {
            worktree.main || main.is_none()
        };
        let name = match (leads, worktree.main) {
            (true, _) => repo,
            (false, true) => format!("{repo}/main"),
            (false, false) => format!("{repo}/{}", folder(&here)),
        };
        known.push(Project {
            name,
            title: worktree.title.clone().filter(|_| !worktree.main),
            path: here,
        });
    }
    if !known.iter().any(|project| project.path == launch) {
        known.insert(
            0,
            Project {
                name: folder(launch),
                title: None,
                path: launch.to_owned(),
            },
        );
    }
    let names: Vec<_> = known.iter().map(|project| plain(&project.name)).collect();
    for (project, name) in known.iter_mut().zip(&names) {
        if names.iter().filter(|other| *other == name).count() > 1 {
            project.name = project.path.to_string_lossy().into_owned();
        }
    }
    known
}

#[cfg(test)]
mod tests;
