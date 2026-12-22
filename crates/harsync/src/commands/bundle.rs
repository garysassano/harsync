//! `bundle` and its subcommands.

use std::process::ExitCode;

use harsync_core::bundles::{
    BundleItemAction, BundleItemReport, discover_source, prune_removed_bundles, remove_bundle,
    update_bundles,
};
use harsync_core::lockfile::LockfileSet;
use harsync_core::{Code, Coded, Env};
use serde::Serialize;

use super::Session;
use crate::cli::Cli;
use crate::output::{outln, print_json};

pub fn discover(args: &Cli, source: &str, git_ref: Option<&str>) -> anyhow::Result<ExitCode> {
    let env = Env::from_process()?;
    let discovery = discover_source(source, git_ref, &env)?;

    if args.json {
        print_json(&discovery)?;
    } else {
        if !discovery.commit.is_empty() {
            outln!(
                "Source: {} ({})",
                discovery.source,
                &discovery.commit[..discovery.commit.len().min(8)]
            );
        } else {
            outln!("Source: {}", discovery.source);
        }
        if discovery.plugins.is_empty() {
            outln!("No Agent Plugins packages found.");
        }
        for plugin in &discovery.plugins {
            let ver = if plugin.version.is_empty() {
                String::new()
            } else {
                format!(" v{}", plugin.version)
            };
            outln!("  {}{ver} ({})", plugin.name, plugin.path);
            if let Some(prob) = &plugin.problem {
                outln!("    problem: {prob}");
            }
            if !plugin.skills.is_empty() {
                let names: Vec<&str> = plugin.skills.iter().map(|s| s.name.as_str()).collect();
                outln!("    skills: {}", names.join(", "));
            }
            if !plugin.mcps.is_empty() {
                let names: Vec<&str> = plugin.mcps.iter().map(|m| m.name.as_str()).collect();
                outln!("    mcp: {}", names.join(", "));
            }
            for skip in &plugin.skipped {
                outln!("    skipped {} '{}': {}", skip.kind, skip.name, skip.reason);
            }
        }
        for warn in &discovery.warnings {
            eprintln!("warning: {warn}");
        }
    }
    Ok(ExitCode::SUCCESS)
}

pub fn update(
    args: &Cli,
    dry_run: bool,
    force: bool,
    names: &[String],
) -> anyhow::Result<ExitCode> {
    let Session { env, cfg, store } = Session::load(args)?;

    let mut locks = LockfileSet::load_for_config(&cfg)?;
    let reports = if dry_run {
        let mut state = store.load_readonly()?;
        update_bundles(names, &cfg, &mut locks, &mut state, &env, true, force)?
    } else {
        let lock = store.try_lock()?;
        let mut state = store.recover_and_load(&lock)?;
        let result = update_bundles(names, &cfg, &mut locks, &mut state, &env, false, force);
        // Also after a failure, so bundles that were applied stay recorded.
        locks.save_all()?;
        store.save_state(&lock, &state)?;
        result?
    };

    if args.json {
        print_json(&reports)?;
    } else {
        if reports.is_empty() {
            outln!("No bundles configured.");
        }
        for rep in &reports {
            let rev = if rep.commit.is_empty() {
                "local".to_string()
            } else {
                rep.commit[..rep.commit.len().min(8)].to_string()
            };
            if rep.skipped_fetch {
                outln!("{} ({rev}): up to date", rep.name);
                continue;
            }
            outln!(
                "{} ({rev}){}:",
                rep.name,
                if dry_run { " [dry-run]" } else { "" }
            );
            print_bundle_items(&rep.items);
            if !rep.new_skills.is_empty() {
                outln!(
                    "  new upstream skills not selected: {}",
                    rep.new_skills.join(", ")
                );
            }
            if !rep.new_mcps.is_empty() {
                outln!(
                    "  new upstream MCP servers not selected: {}",
                    rep.new_mcps.join(", ")
                );
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

pub fn prune(args: &Cli, dry_run: bool, force: bool) -> anyhow::Result<ExitCode> {
    let Session { env, cfg, store } = Session::load(args)?;

    let mut locks = LockfileSet::load_for_config(&cfg)?;
    let reports = if dry_run {
        let mut state = store.load_readonly()?;
        prune_removed_bundles(&cfg, &mut locks, &mut state, &env, true, force)?
    } else {
        let lock = store.try_lock()?;
        let mut state = store.recover_and_load(&lock)?;
        let result = prune_removed_bundles(&cfg, &mut locks, &mut state, &env, false, force);
        locks.save_all()?;
        store.save_state(&lock, &state)?;
        result?
    };

    if args.json {
        print_json(&reports)?;
    } else if reports.is_empty() {
        outln!("No orphaned bundles to prune.");
    } else {
        for rep in &reports {
            outln!(
                "Pruned bundle '{}'{}",
                rep.name,
                if dry_run { " [dry-run]" } else { "" }
            );
            print_bundle_items(&rep.items);
        }
        if !dry_run {
            eprintln!("note: run `harsync apply` to prune any dangling skill links or MCP entries");
        }
    }
    Ok(ExitCode::SUCCESS)
}

pub fn remove(args: &Cli, force: bool, name: &str) -> anyhow::Result<ExitCode> {
    let Session { env, cfg, store } = Session::load(args)?;

    let lock = store.try_lock()?;
    let mut state = store.recover_and_load(&lock)?;
    let mut locks = LockfileSet::load_for_config(&cfg)?;

    if !cfg.bundles.contains_key(name)
        && !state.bundles.contains_key(name)
        && locks.get_bundle(&cfg, name).is_none()
    {
        return Err(anyhow::Error::new(
            Coded::new(Code::ConfigInvalid, format!("unknown bundle '{name}'"))
                .with("bundle", name),
        ));
    }

    let result = remove_bundle(name, &cfg, &mut locks, &mut state, &env, force);
    // Also after a failure, so what was removed is not looked for again.
    locks.save_all()?;
    store.save_state(&lock, &state)?;
    let items = result?;

    if args.json {
        #[derive(Serialize)]
        struct RemoveOutput {
            bundle: String,
            items: Vec<BundleItemReport>,
        }
        print_json(&RemoveOutput {
            bundle: name.to_string(),
            items,
        })?;
    } else {
        outln!("Removed bundle '{name}':");
        print_bundle_items(&items);
        if cfg.bundles.contains_key(name) {
            eprintln!(
                "note: remove [bundles.{name}] from config.toml if you no longer want it managed."
            );
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn print_bundle_items(items: &[BundleItemReport]) {
    if items.is_empty() {
        outln!("  (no item changes)");
        return;
    }
    for item in items {
        let sym = match item.action {
            BundleItemAction::Install => "+",
            BundleItemAction::Update => "~",
            BundleItemAction::Remove => "-",
            BundleItemAction::UpToDate => "=",
            BundleItemAction::Modified => "!",
        };
        match &item.detail {
            Some(detail) => outln!("  {sym} {} {} ({detail})", item.kind, item.name),
            None => outln!("  {sym} {} {}", item.kind, item.name),
        }
    }
}
