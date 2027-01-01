//! Removal of stores whose checkout was deleted, without a command from the user.

use std::{
    os::unix::process::CommandExt,
    process::{Command, Stdio},
};

use anyhow::{Context, Result};
use gitcortex_store::{
    branch,
    cleanup::{self, Fate, Preview},
};

use super::storage::{format_bytes, Switch};
use crate::style::{header_style, hint_style, name_style, paint};

const DAY: u64 = 86_400;

/// Start today's run in the background. Never fails or delays the hook. A process
/// of its own, because looking for a checkout on a dead network share can block.
pub fn start_if_due() {
    if let Err(error) = try_start() {
        tracing::debug!("automatic cleanup not started: {error:#}");
    }
}

fn try_start() -> Result<()> {
    let root = std::path::absolute(branch::data_root())?;
    if !cleanup::claim_run_now(&root)? {
        return Ok(());
    }
    Command::new(std::env::current_exe()?)
        .arg("__storage-cleanup")
        .env("GCX_STORE_PATH", &root)
        .current_dir(&root)
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("start the cleanup process")?;
    Ok(())
}

pub fn run_worker() -> Result<()> {
    Ok(cleanup::run_now(&branch::data_root())?)
}

pub fn run(switch: Option<Switch>) -> Result<()> {
    let root = branch::data_root();
    if let Some(switch) = switch {
        cleanup::set_off(&root, switch == Switch::Off)
            .context("cannot change the automatic cleanup switch")?;
    }
    let title = paint(header_style(), "automatic cleanup:");
    let off = cleanup::is_off(&root);
    let unavailable = cleanup::unavailable(&root);
    if off {
        println!("{title} off. Switch it on with `gcx storage auto-cleanup on`.");
    } else if let Some(why) = unavailable {
        println!("{title} not available: {why}.");
    } else {
        println!(
            "{title} on, at most once a day after a git hook. Next run: {}. Switch it off with `gcx storage auto-cleanup off`.",
            next_run_label(cleanup::next_run(&root), now()),
        );
    }
    if switch.is_none() {
        if off || unavailable.is_some() {
            println!("If it ran:");
        }
        print_preview(&cleanup::preview_now(&root)?);
    }
    println!("Log: {}", cleanup::log_path(&root).display());
    Ok(())
}

fn print_preview(stores: &[Preview]) {
    if stores.is_empty() {
        println!(
            "{}",
            paint(hint_style(), "No store has a missing checkout.")
        );
    }
    for store in stores {
        println!(
            "{}  {:>9}  {}  {}",
            paint(hint_style(), &store.store),
            paint(name_style(), &format_bytes(store.bytes)),
            store.checkout.display(),
            fate_label(&store.fate, now()),
        );
    }
}

fn fate_label(fate: &Fate, now: u64) -> String {
    match fate {
        Fate::Removable => "removed by the next run".to_owned(),
        Fate::InUse => "kept: in use".to_owned(),
        Fate::Kept(why) => format!("kept: {why}"),
        Fate::Waiting(until) => match until.saturating_sub(now).div_ceil(DAY) {
            0 | 1 => "removed in about 1 day if it stays unused".to_owned(),
            days => format!("removed in about {days} days if it stays unused"),
        },
    }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |age| age.as_secs())
}

fn next_run_label(due: Option<u64>, now: u64) -> String {
    match due.map(|due| due.saturating_sub(now).div_ceil(3600)) {
        None => "a day after the next hook".to_owned(),
        Some(0) => "after the next hook".to_owned(),
        // Written while the clock was wrong. The next hook corrects it.
        Some(25..) => "a day after the next hook".to_owned(),
        Some(hours) => format!("after the first hook in {hours} h"),
    }
}
