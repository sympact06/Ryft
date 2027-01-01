//! Which profile the `ryft` command commits and pushes with in a
//! repository: the one the repository belongs to, which needn't be the
//! profile active in the window.

use std::path::Path;

use ryft_config::{AppState, Profile};
use serde::{Deserialize, Serialize};

/// Why a profile was chosen, strongest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileReason {
    /// `--profile` named it.
    Requested,
    /// The user chose "Always use this profile" for the repository.
    Remembered,
    /// The repository's own `user.email` is the profile's.
    RepositoryEmail,
    /// The repository is inside the profile's clone folder.
    CloneFolder,
    /// The GitHub remote's owner is the profile's GitHub account.
    GitHubOwner,
    /// Only this profile has the repository in its recent repositories or
    /// tabs. Weakest, since opening a repository for the command adds it to
    /// the active profile's tabs.
    Recent,
    /// There is only one profile.
    OnlyProfile,
    /// Nothing points at a profile, so the active one is used.
    NoSignal,
}

impl ProfileReason {
    /// Why, for the approval dialog and the command's output.
    pub fn describe(self) -> &'static str {
        match self {
            ProfileReason::Requested => "asked for with --profile",
            ProfileReason::Remembered => "you chose it for this repository",
            ProfileReason::RepositoryEmail => "the repository's email is this profile's",
            ProfileReason::CloneFolder => "the repository is in this profile's clone folder",
            ProfileReason::Recent => "only this profile opened the repository",
            ProfileReason::GitHubOwner => "the GitHub remote belongs to this profile's account",
            ProfileReason::OnlyProfile => "it's the only profile",
            ProfileReason::NoSignal => "nothing points at another profile",
        }
    }

    /// Whether the profile is sure enough to use without asking. `Requested`
    /// and `Recent` aren't, since an agent's own request causes them: it
    /// names the profile, and Ryft adds the repository to the active
    /// profile's tabs to answer it.
    pub fn is_certain(self) -> bool {
        matches!(
            self,
            ProfileReason::Remembered
                | ProfileReason::RepositoryEmail
                | ProfileReason::CloneFolder
                | ProfileReason::GitHubOwner
                | ProfileReason::OnlyProfile
        )
    }

    /// Whether the repository itself points at the profile, rather than
    /// Ryft falling back to the active one.
    pub fn is_signal(self) -> bool {
        !matches!(self, ProfileReason::OnlyProfile | ProfileReason::NoSignal)
    }
}

/// What the repository says about its owner, read off the main thread.
#[derive(Clone, Debug, Default)]
pub struct RepositorySignals {
    pub email: Option<String>,
    pub remote_urls: Vec<String>,
}

impl RepositorySignals {
    pub fn read(workdir: &Path) -> RepositorySignals {
        RepositorySignals {
            email: ryft_git::repository_email(workdir),
            remote_urls: ryft_git::load_snapshot(workdir)
                .map(|snapshot| {
                    snapshot
                        .remotes
                        .into_iter()
                        .map(|remote| remote.url)
                        .collect()
                })
                .unwrap_or_default(),
        }
    }
}

/// The key the remembered choice is stored under.
pub fn repository_key(workdir: &Path) -> String {
    workdir.display().to_string()
}

/// The profile the repository belongs to and why. Each rule must point at
/// exactly one profile; an ambiguous rule falls through to the next.
pub fn suggest<'a>(
    profiles: &'a [Profile],
    state: &AppState,
    active: &'a Profile,
    workdir: &Path,
    signals: &RepositorySignals,
) -> (&'a Profile, ProfileReason) {
    if profiles.len() <= 1 {
        return (
            profiles.first().unwrap_or(active),
            ProfileReason::OnlyProfile,
        );
    }
    let by_id = |id: &str| profiles.iter().find(|profile| profile.id == id);
    let only = |matches: Vec<&'a Profile>| match matches.as_slice() {
        [profile] => Some(*profile),
        _ => None,
    };
    if let Some(profile) = state
        .repository_profiles
        .get(&repository_key(workdir))
        .and_then(|id| by_id(id))
    {
        return (profile, ProfileReason::Remembered);
    }
    if let Some(email) = &signals.email
        && let Some(profile) = only(
            profiles
                .iter()
                .filter(|profile| {
                    profile
                        .author_email
                        .trim()
                        .eq_ignore_ascii_case(email.trim())
                })
                .collect(),
        )
    {
        return (profile, ProfileReason::RepositoryEmail);
    }
    // The deepest clone folder wins, so a work folder inside the home
    // folder another profile clones into still counts.
    let mut folders: Vec<(&Profile, usize)> = profiles
        .iter()
        .filter_map(|profile| {
            let folder = profile.clone_directory.as_ref()?;
            let folder = crate::signing::expand_home(&folder.to_string_lossy());
            workdir
                .starts_with(&folder)
                .then(|| (profile, folder.components().count()))
        })
        .collect();
    folders.sort_by_key(|(_, depth)| std::cmp::Reverse(*depth));
    match folders.as_slice() {
        [(profile, _)] => return (profile, ProfileReason::CloneFolder),
        [(profile, deepest), (_, next), ..] if deepest > next => {
            return (profile, ProfileReason::CloneFolder);
        }
        _ => {}
    }
    let owners: Vec<String> = signals
        .remote_urls
        .iter()
        .filter_map(|url| ryft_github::parse_remote_url(url))
        .filter(|(host, _)| host.contains("github"))
        .map(|(_, slug)| slug.owner.to_ascii_lowercase())
        .collect();
    if let Some(profile) = only(
        profiles
            .iter()
            .filter(|profile| {
                profile
                    .github
                    .as_ref()
                    .is_some_and(|account| owners.contains(&account.login.to_ascii_lowercase()))
            })
            .collect(),
    ) {
        return (profile, ProfileReason::GitHubOwner);
    }
    if let Some(profile) = only(
        profiles
            .iter()
            .filter(|profile| {
                state
                    .recent_for(&profile.id)
                    .iter()
                    .any(|recent| recent.path == workdir)
                    || state
                        .open_tabs
                        .get(&profile.id)
                        .is_some_and(|tabs| tabs.repositories.iter().any(|path| path == workdir))
            })
            .collect(),
    ) {
        return (profile, ProfileReason::Recent);
    }
    (active, ProfileReason::NoSignal)
}

/// The profile named `name`, matched without regard to case.
pub fn find_by_name<'a>(profiles: &'a [Profile], name: &str) -> Option<&'a Profile> {
    profiles
        .iter()
        .find(|profile| profile.name.trim().eq_ignore_ascii_case(name.trim()))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use ryft_config::{GitHubAccount, OpenTabs, TokenSource};

    use super::*;

    fn profile(id: &str, email: &str) -> Profile {
        Profile {
            id: id.into(),
            name: id.into(),
            author_email: email.into(),
            ..Profile::default()
        }
    }

    #[test]
    fn the_strongest_unambiguous_signal_picks_the_profile() {
        let work_dir = PathBuf::from("/src/work/api");
        let mut work = profile("work", "me@work.example");
        work.clone_directory = Some(PathBuf::from("/src/work"));
        let mut personal = profile("personal", "me@home.example");
        personal.clone_directory = Some(PathBuf::from("/src"));
        personal.github = Some(GitHubAccount {
            login: "Me".into(),
            user_id: 1,
            name: None,
            avatar_url: String::new(),
            token_source: TokenSource::default(),
        });
        let profiles = vec![personal.clone(), work.clone()];
        let mut state = AppState::default();
        let active = &profiles[0];
        let pick = |state: &AppState, signals: &RepositorySignals| {
            let (profile, reason) = suggest(&profiles, state, active, &work_dir, signals);
            (profile.id.clone(), reason)
        };
        let github = RepositorySignals {
            email: None,
            remote_urls: vec!["git@github.com:me/api.git".into()],
        };

        // The deeper clone folder beats the GitHub owner.
        assert_eq!(
            pick(&state, &github),
            ("work".into(), ProfileReason::CloneFolder)
        );
        // The repository's email beats the clone folder.
        let email = RepositorySignals {
            email: Some("ME@home.example".into()),
            ..github.clone()
        };
        assert_eq!(
            pick(&state, &email),
            ("personal".into(), ProfileReason::RepositoryEmail)
        );
        // A remembered choice beats everything but --profile.
        state
            .repository_profiles
            .insert(repository_key(&work_dir), "work".into());
        assert_eq!(
            pick(&state, &email),
            ("work".into(), ProfileReason::Remembered)
        );

        // Without folders, the GitHub owner and then tabs of one profile.
        let mut plain = vec![profile("personal", "a@x"), profile("work", "b@x")];
        plain[0].github = personal.github.clone();
        let state = AppState::default();
        let (picked, reason) = suggest(&plain, &state, &plain[1], &work_dir, &github);
        assert_eq!(
            (picked.id.as_str(), reason),
            ("personal", ProfileReason::GitHubOwner)
        );
        let mut tabs = AppState::default();
        tabs.open_tabs.insert(
            "work".into(),
            OpenTabs {
                repositories: vec![work_dir.clone()],
                active: None,
            },
        );
        let (picked, reason) = suggest(
            &plain,
            &tabs,
            &plain[0],
            &work_dir,
            &RepositorySignals::default(),
        );
        assert_eq!(
            (picked.id.as_str(), reason),
            ("work", ProfileReason::Recent)
        );
        let (picked, reason) = suggest(
            &plain,
            &state,
            &plain[1],
            &work_dir,
            &RepositorySignals::default(),
        );
        assert_eq!(
            (picked.id.as_str(), reason),
            ("work", ProfileReason::NoSignal)
        );
    }
}
