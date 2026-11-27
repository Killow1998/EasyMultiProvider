use super::{Counter, Files, git, git_in, read_tree};
use crate::Result;
use std::{collections::BTreeSet, fs, path::Path};
const CORE: &str = "crates/emp-app/src/";
const LEGACY_TEAM: &str = "modules/legacy_v2/team/";
const TEAM_CLIENT: &str = "crates/emp-app/src/modules/team_client/";
const LEGACY_AERO: &str = "modules/legacy_v2/aero/";
const BACKEND: &str = "modules/backend/";
const USAGE: &str = "usage: cargo xtask core-budget --base REV [--head REV]";

#[derive(Default)]
struct Totals {
    production: i64,
    api2: i64,
    transition: i64,
    legacy_team: i64,
    legacy_aero: i64,
}

impl Totals {
    fn measure(path: &str, production: i64, deduct_legacy_team: bool) -> Self {
        let mut totals = Self {
            production,
            ..Self::default()
        };
        if deduct_legacy_team && path.starts_with(LEGACY_TEAM) {
            totals.legacy_team = production;
        }
        if path.starts_with(LEGACY_AERO) {
            totals.legacy_aero = production;
        }
        if path.starts_with(LEGACY_TEAM)
            || path.starts_with(LEGACY_AERO)
            || matches!(
                path,
                "modules/legacy_v2/team_http.rs"
                    | "modules/legacy_v2/policy/v2_team.rs"
                    | "modules/legacy_v2/runtime.rs"
                    | "modules/legacy_v2/ui.rs"
            )
        {
            totals.api2 = production;
        } else if matches!(
            path,
            "modules/team_client/transition.rs"
                | "services/modules/team_transition.rs"
                | "modules/legacy_v2/policy/team_transition.rs"
        ) {
            totals.transition = production;
        }
        totals
    }

    fn add(&mut self, other: &Self) {
        self.production += other.production;
        self.api2 += other.api2;
        self.transition += other.transition;
        self.legacy_team += other.legacy_team;
        self.legacy_aero += other.legacy_aero;
    }
}

fn print_row(path: &str, old: &Totals, new: &Totals) {
    let delta = new.production - old.production;
    let api2 = new.api2 - old.api2;
    let transition = new.transition - old.transition;
    let steady = delta - api2 - transition - old.legacy_team;
    println!(
        "{path}\t{delta:+}\t{steady:+}\t{api2:+}\t{transition:+}\t{}\t{}\t{}",
        old.legacy_team, old.legacy_aero, new.legacy_aero
    );
}

fn repo_worktree(root: &Path) -> Result<Files<String>> {
    let paths = git(git_in(root).args([
        "ls-files",
        "-z",
        "--cached",
        "--others",
        "--exclude-standard",
        "--",
        CORE,
    ]))?;
    let paths = std::str::from_utf8(&paths).map_err(|error| error.to_string())?;
    paths
        .split('\0')
        .filter(|path| path.ends_with(".rs") && root.join(path).is_file())
        .map(|path| {
            fs::read_to_string(root.join(path))
                .map(|source| (path.to_owned(), source))
                .map_err(|error| format!("{path}: {error}"))
        })
        .collect()
}

pub(crate) fn run(args: &[String]) -> Result {
    let (base, head) = match args {
        [flag, base] if flag == "--base" => (base, None),
        [flag, base, with, head] if flag == "--base" && with == "--head" => (base, Some(head)),
        _ => return Err(USAGE.into()),
    };
    if std::iter::once(base)
        .chain(head)
        .any(|rev| rev.starts_with('-') || rev.is_empty())
    {
        return Err(USAGE.into());
    }
    let root = Path::new(".");
    let before = read_tree(root, base)?;
    let after = if let Some(head) = head {
        read_tree(root, head)?
    } else {
        repo_worktree(root)?
    };
    let counter = Counter::new();
    let old_counts = counter.count(&before);
    let new_counts = counter.count(&after);
    let paths: BTreeSet<_> = old_counts
        .keys()
        .chain(new_counts.keys())
        .filter(|path| path.starts_with(CORE))
        .collect();
    let team_migration = !before.keys().any(|path| path.starts_with(TEAM_CLIENT))
        && after.keys().any(|path| path.starts_with(TEAM_CLIENT));
    let (mut baseline, mut current) = (Totals::default(), Totals::default());
    let (mut aero_baseline, mut aero_current) = (Totals::default(), Totals::default());
    println!(
        "path\tcore delta\tsteady\tapi2 delta\ttransition delta\tTeam baseline deduction\tAero API2 base\tAero API2 current"
    );
    for path in paths {
        let relative = &path[CORE.len()..];
        let old = Totals::measure(
            relative,
            old_counts.get(path).map_or(0, |counts| counts.production),
            team_migration,
        );
        let new = Totals::measure(
            relative,
            new_counts.get(path).map_or(0, |counts| counts.production),
            false,
        );
        if relative.starts_with(LEGACY_AERO) || relative.starts_with(BACKEND) {
            aero_baseline.add(&old);
            aero_current.add(&new);
        } else {
            baseline.add(&old);
            current.add(&new);
        }
        if [
            new.production - old.production,
            new.api2 - old.api2,
            new.transition - old.transition,
            old.legacy_team,
            old.legacy_aero,
            new.legacy_aero,
        ]
        .into_iter()
        .any(|lines| lines != 0)
        {
            print_row(relative, &old, &new);
        }
    }
    print_row(
        "Aero legacy and shared backend",
        &aero_baseline,
        &aero_current,
    );
    print_row("other Core", &baseline, &current);
    baseline.add(&aero_baseline);
    current.add(&aero_current);
    print_row("total", &baseline, &current);
    Ok(())
}
