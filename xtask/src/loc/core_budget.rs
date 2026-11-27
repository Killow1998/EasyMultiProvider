use super::{Counter, Files, git, git_in, read_tree};
use crate::Result;
use std::{collections::BTreeSet, fs, path::Path};
use syn::{Field, FieldValue, ImplItemFn, ItemFn, Member, spanned::Spanned, visit::Visit};

const CORE: &str = "crates/emp-app/src/";
const LEGACY_TEAM: &str = "modules/legacy_v2/team/";
const LEGACY_POLICY: &str = "modules/legacy_v2/policy.rs";
const USAGE: &str = "usage: cargo xtask core-budget --base REV [--head REV]";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lifetime {
    Steady,
    Api2,
    Transition,
}

struct Segment {
    name: String,
    first: usize,
    last: usize,
    lifetime: Lifetime,
}

#[derive(Default)]
struct Totals {
    production: i64,
    api2: i64,
    transition: i64,
    legacy_team: i64,
}

struct Sections<'a> {
    path: &'a str,
    segments: Vec<Segment>,
}

impl Sections<'_> {
    fn function(&mut self, name: &syn::Ident, span: proc_macro2::Span) {
        let name = name.to_string();
        let lifetime = match (self.path, name.as_str()) {
            (
                LEGACY_POLICY,
                "check_legacy_route"
                | "replacement_account"
                | "team_active"
                | "run_team"
                | "source"
                | "image_candidate"
                | "access",
            )
            | ("modules/legacy_v2/mod.rs", "team_worker") => Lifetime::Api2,
            ("modules/team_client.rs", "drain")
            | ("services/modules.rs", "bind_team" | "team_legacy_background") => {
                Lifetime::Transition
            }
            (
                "modules/legacy_v2/team/access.rs",
                "native_usage_grant"
                | "native_usage_scope"
                | "public_error"
                | "unavailable_providers",
            )
            | ("modules/legacy_v2/team/mod.rs", "display_budget_notice" | "take_desktop_notice")
            | ("modules/legacy_v2/team/budget_notices.rs", "display" | "take_desktop") => {
                Lifetime::Steady
            }
            _ => return,
        };
        self.record(name, span, lifetime);
    }

    fn record(&mut self, name: String, span: proc_macro2::Span, lifetime: Lifetime) {
        self.segments.push(Segment {
            name,
            first: span.start().line,
            last: span.end().line,
            lifetime,
        });
    }

    fn api2_field(&mut self, name: &syn::Ident, span: proc_macro2::Span) {
        if self.path == "modules/team_access.rs"
            && matches!(name.to_string().as_str(), "legacy" | "legacy_team")
            || self.path == LEGACY_POLICY && name == "legacy_team"
        {
            self.record(name.to_string(), span, Lifetime::Api2);
        }
    }
}

impl<'ast> Visit<'ast> for Sections<'_> {
    fn visit_item_fn(&mut self, function: &'ast ItemFn) {
        self.function(&function.sig.ident, function.span());
        syn::visit::visit_item_fn(self, function);
    }

    fn visit_impl_item_fn(&mut self, method: &'ast ImplItemFn) {
        self.function(&method.sig.ident, method.span());
        syn::visit::visit_impl_item_fn(self, method);
    }

    fn visit_field(&mut self, field: &'ast Field) {
        if let Some(name) = &field.ident {
            self.api2_field(name, field.span());
        }
    }

    fn visit_field_value(&mut self, field: &'ast FieldValue) {
        if let Member::Named(name) = &field.member {
            self.api2_field(name, field.span());
        }
    }
}

impl Totals {
    fn measure(
        path: &str,
        source: &str,
        production: i64,
        baseline: bool,
    ) -> Result<(Self, Vec<Segment>)> {
        let legacy_team = path.starts_with(LEGACY_TEAM);
        let mut totals = Self {
            production,
            ..Self::default()
        };
        if production == 0 {
            return Ok((totals, Vec::new()));
        }
        if legacy_team && baseline {
            totals.legacy_team = production;
            totals.api2 = production;
            return Ok((totals, Vec::new()));
        }
        if legacy_team
            || matches!(
                path,
                "modules/legacy_v2/policy/v2_team.rs"
                    | "modules/legacy_v2/runtime.rs"
                    | "modules/legacy_v2/aero/catalog.rs"
                    | "modules/legacy_v2/ui.rs"
            )
        {
            totals.api2 = production;
        }
        let mut sections = Sections {
            path,
            segments: Vec::new(),
        };
        let syntax = syn::parse_file(source).map_err(|error| format!("{path}: {error}"))?;
        sections.visit_file(&syntax);
        for segment in &sections.segments {
            let lines = (segment.last - segment.first + 1) as i64;
            match segment.lifetime {
                Lifetime::Steady => totals.api2 -= lines,
                Lifetime::Api2 => totals.api2 += lines,
                Lifetime::Transition => totals.transition += lines,
            }
        }
        Ok((totals, sections.segments))
    }

    fn add(&mut self, other: &Self) {
        self.production += other.production;
        self.api2 += other.api2;
        self.transition += other.transition;
        self.legacy_team += other.legacy_team;
    }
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
    let mut baseline = Totals::default();
    let mut current = Totals::default();
    println!("path\tcore delta\tsteady\tapi2 delta\ttransition delta\tlegacy baseline\tsections");
    for path in paths {
        let relative = &path[CORE.len()..];
        let (old, _) = Totals::measure(
            relative,
            before.get(path).map_or("", String::as_str),
            old_counts.get(path).map_or(0, |counts| counts.production),
            true,
        )?;
        let (new, sections) = Totals::measure(
            relative,
            after.get(path).map_or("", String::as_str),
            new_counts.get(path).map_or(0, |counts| counts.production),
            false,
        )?;
        let delta = new.production - old.production;
        let api2 = new.api2 - old.api2;
        let transition = new.transition - old.transition;
        let steady = delta - api2 - transition - old.legacy_team;
        baseline.add(&old);
        current.add(&new);
        if [delta, api2, transition, old.legacy_team]
            .into_iter()
            .any(|lines| lines != 0)
        {
            let ranges = sections
                .iter()
                .map(|section| {
                    format!(
                        "{}-{} {} {}",
                        section.first,
                        section.last,
                        section.name,
                        match section.lifetime {
                            Lifetime::Steady => "a",
                            Lifetime::Api2 => "b",
                            Lifetime::Transition => "c",
                        }
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            println!(
                "{relative}\t{delta:+}\t{steady:+}\t{api2:+}\t{transition:+}\t{}\t{ranges}",
                old.legacy_team
            );
        }
    }
    let delta = current.production - baseline.production;
    let api2 = current.api2 - baseline.api2;
    let transition = current.transition - baseline.transition;
    let legacy_team = baseline.legacy_team;
    println!(
        "total\t{delta:+}\t{:+}\t{api2:+}\t{transition:+}\t{legacy_team}",
        delta - api2 - transition - legacy_team
    );
    Ok(())
}
