//! How posts reach a lead (spec section 4, "How posts reach a lead"): not as turns in
//! its pane for every post but through a board waiter the lead runs as a background
//! Bash command, which ends when a post is unread and so wakes the lead only then, with its
//! Stop hook as the backstop and the watch saying when it is not listening.
//!
//! One cursor, one source of truth: `lead_repo.told_upto` on the board, the last message the
//! lead has been told of. A post is unread while it is on the lead's repo board, after that
//! cursor, not the lead's own and not a progress post, which is its task's doing line and
//! asks nothing of the lead (`Store::tell_lead`, #187). `unread` and the Stop hook tell
//! and move it, after the telling and only from where they read it, so a telling
//! that fails moves nothing and a post is never skipped. The waiter never moves it: telling
//! happens where the lead sees the text, and Claude Code's notice of a background command's
//! end does not carry its output.
//!
//! A lead may lead several repos, its home repo and the repos it joined (spec 3b), and
//! listens once for all of them: one waiter holds every repo's lock, `unread` and the Stop
//! hook read every board, and "listening" is judged per lead, never per repo: a lead
//! listens while every repo it leads has its lock held (`unheld`). With no repo, `tower lead
//! wait` and `tower lead unread` act for the lead whose attached Claude session asks, on
//! every repo it leads; with a repo they act on that board alone, as they always have.
//!
//! - `wait`: `tower lead wait R<n>` holds the board's listener lock (below) until a post is
//!   unread, then prints one line saying how many and ends. With posts already unread it
//!   ends at once, so a post landing between one waiter's end and the next is never
//!   skipped. Claude Code puts no time limit on a background command in a terminal session,
//!   so an idle lead is never woken for nothing. Once it holds the lock it takes the lead's
//!   count of turns as the watch's baseline, when every repo the lead leads is then
//!   covered. `tower lead wait` holds the lock of each repo its lead leads, read afresh on
//!   every look, so a join or a leave needs no re-arm.
//! - `unread`: `tower lead unread R<n>` prints one line per unread post (`line`) and tells
//!   them; then, if a listener for the repo already runs, one line saying so, so a lead
//!   whose waiter was stopped by a newer one does not arm a third. A post on a joined repo
//!   outside the lead's piece there is marked (`OUTSIDE_PIECE`), here and by the Stop hook.
//! - The listener lock: a waiter holds an exclusive lock on a file beside the
//!   board (`lock_path`) while it runs, which the kernel drops when it ends however it
//!   ends, with its process id in the file. The newest wins: one starting while another
//!   holds the lock stops that one first, so the one the lead armed last always has it, and
//!   one orphaned by a Claude Code that went away never blocks a re-arm or reads as
//!   listening for long. A held lock is what "listening" means.
//! - `hook`: `tower lead hook`, the plugin's Stop hook. For the Claude session a lead
//!   attached (`tower lead attach`), it blocks the end of the turn while posts are unread,
//!   naming them and so telling them, and counts a turn it lets end with no listener running
//!   (`lead.turns`); any other session passes. For a turn that ends on an API error, Claude
//!   Code runs StopFailure instead, which only counts (`turn_failed`).
//! - `check_leads`: the watch, each look, for every registered lead: no listener
//!   running while it has no attached Claude session for `NO_SESSION_GRACE`, or its Claude
//!   session gone from `claude agents --json`, or idle having finished a turn with no
//!   listener since the watch last saw one running or first saw it with none (the Stop
//!   hook's count of such turns moved), opens
//!   one "lead not listening" episode (one awareness item for the owner, on its home board,
//!   naming every repo it leads); a listener running on every repo again resolves it. A lead woken by its waiter's end re-arms in that turn, so the gap
//!   between the end and the re-arm never raises one. No terminal is asked. Leads raised in
//!   one look whose last turns ended on the same API error (the text the StopFailure hook
//!   recorded, `turn_error`) are one item for the owner naming each: each lead's own
//!   episode and thread still open, as a record with no item, and the item's thread
//!   resolves once the last lead it names listens again or is taken off (#146).

use std::collections::HashMap;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};

use crate::board::{RepoId, RepoOf, Stage, ThreadId};
use crate::deliver::{Post, sanitise};
use crate::store::{LeadRepos, Store, listed as in_words};
use crate::terminal::{self, Listed};

/// How often a stream looks at the board for new posts.
pub const LOOK_EVERY: Duration = Duration::from_secs(1);
/// The most characters of a post's text a line carries: its first words, never its body.
pub const FIRST_WORDS: usize = 80;
/// How long a starting stream waits for its lock before taking it as a stream's, so a
/// watch probing it at that moment does not count as one.
const PROBE_WAIT: Duration = Duration::from_millis(500);
/// How long a starting stream waits for the stream it stopped to let go of the lock.
const STOP_WAIT: Duration = Duration::from_secs(3);
/// The most posts a Stop hook names; the rest are counted.
const HOOK_NAMES: usize = 50;
/// The most in-progress tasks a compacted lead is told of; the rest are counted.
const COMPACT_TASKS: usize = 10;

/// How long the watch sees a registered lead with no attached Claude session and no
/// listener before it says the lead is not listening: long enough for a lead the
/// dashboard started to boot Claude and arm its waiter.
pub const NO_SESSION_GRACE: i64 = 5 * 60;

/// The watch's memory, for `check_leads`, of when it first saw each lead with no attached
/// Claude session and no listener, by its repo and registered session name (lower case),
/// so a new lead on the same repo is never taken for one it replaced.
pub type Unheard = HashMap<(RepoId, String), i64>;

/// One post as a line: "[T3 #12] dev-2: plan: read the bookmarks spec...", its text cut
/// to its first words, on one line, with nothing that could drive a terminal. For a lead of
/// `several` repos every line names its board first, "[R2 T3 #12] dev-2: ...", and a post
/// on a repo the lead joined that is outside its piece there (`Post::outside`) says so at
/// its end, with what the lead does with it (spec 3b).
pub fn line(post: &Post, several: bool) -> String {
    let board = if several {
        format!("{} ", post.repo)
    } else {
        String::new()
    };
    let about = post.task.map(|t| format!(" {t}")).unwrap_or_default();
    let author: String = sanitise(&post.author).split_whitespace().collect();
    let outside = if post.outside {
        format!(" ({OUTSIDE_PIECE})")
    } else {
        String::new()
    };
    format!(
        "[{board}{}{about}] {author}: {}{outside}",
        post.thread,
        first_words(&post.text)
    )
}

/// What marks an unread post on a joined repo outside the lead's piece there, at the end of
/// its line.
pub const OUTSIDE_PIECE: &str = "outside your piece: pass it to the owner once, do not work it";

/// `text` on one line, cut at a word to `FIRST_WORDS` characters with "..." when longer.
fn first_words(text: &str) -> String {
    let flat = sanitise(text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if flat.chars().count() <= FIRST_WORDS {
        return flat;
    }
    let cut: String = flat.chars().take(FIRST_WORDS).collect();
    let cut = match cut.rfind(' ') {
        Some(at) if at > 0 => &cut[..at],
        _ => cut.as_str(),
    };
    format!("{cut}...")
}

/// The lock file a stream for `repo` holds, beside the board: "board.db.R1.stream".
pub fn lock_path(db: &Path, repo: RepoId) -> PathBuf {
    let mut name = db.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{repo}.stream"));
    db.with_file_name(name)
}

fn open_lock(path: &Path) -> Result<File> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .with_context(|| format!("cannot open the stream lock {}", path.display()))
}

/// Whether a stream for `repo` runs: whether its lock is held (`look`). Never makes the lock
/// file: with none, no stream runs, and a look racing `tower repo remove` leaves nothing
/// behind for the removed repo.
pub fn listening(db: &Path, repo: RepoId) -> Result<bool> {
    let path = lock_path(db, repo);
    let file = match File::open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            return Err(e)
                .with_context(|| format!("cannot open the stream lock {}", path.display()));
        }
    };
    look(&file, &path)
}

/// Whether the stream lock open as `file` (the one at `path`) is held. Takes the lock for no
/// longer than it takes to look, and lets go explicitly as `Held` does: a child forked
/// meanwhile shares the open file, and closing it would leave the lock held.
fn look(file: &File, path: &Path) -> Result<bool> {
    match file.try_lock() {
        Ok(()) => (file.unlock().map(|()| false))
            .with_context(|| format!("cannot let go of the stream lock {}", path.display())),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(e)) => {
            Err(e).with_context(|| format!("cannot look at the stream lock {}", path.display()))
        }
    }
}

/// The repos of `repos` with no listener running: whose lock nothing holds (`listening`).
/// A lead is listening when this is empty for every repo it leads: listening is judged per
/// lead, never per repo (spec 3b).
pub fn unheld(db: &Path, repos: &[RepoId]) -> Result<Vec<RepoId>> {
    let mut open = Vec::new();
    for &repo in repos {
        if !listening(db, repo)? {
            open.push(repo);
        }
    }
    Ok(open)
}

/// How long a join waits for the lead's running waiter to take the joined repo's lock.
const JOIN_WAIT: Duration = Duration::from_secs(3);

/// After a join: whether a listener holds `joined`'s lock, waiting up to `JOIN_WAIT` for
/// the lead's waiter, while one holds its home repo `home`'s lock, to take it at its next
/// look. So a lead whose waiter covers every repo it leads is covered again before its join
/// returns, and a turn that ends right after is not one ended with no waiter.
pub fn picked_up(db: &Path, home: RepoId, joined: RepoId) -> Result<bool> {
    let until = Instant::now() + JOIN_WAIT;
    loop {
        if listening(db, joined)? {
            return Ok(true);
        }
        if !listening(db, home)? || Instant::now() >= until {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Deletes the lock file at `path`, if there is one.
fn delete_lock(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("cannot delete the stream lock {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// For `repo`, which is not on the board or has no lead any more: deletes its stream lock
/// file unless a listener holds it, which deletes it itself on its next look. Run by `tower
/// repo remove` (also when it refuses a repo not on the board), by `tower lead remove`, and
/// by a `tower lead wait` refused one, so a lock left by a listener killed before that
/// look is cleared.
pub fn forget_stream(db: &Path, repo: RepoId) -> Result<()> {
    let path = lock_path(db, repo);
    let file = match File::open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(e)
                .with_context(|| format!("cannot open the stream lock {}", path.display()));
        }
    };
    match file.try_lock() {
        Ok(()) => delete_lock(&path),
        Err(TryLockError::WouldBlock) => Ok(()),
        Err(TryLockError::Error(e)) => {
            Err(e).with_context(|| format!("cannot look at the stream lock {}", path.display()))
        }
    }
}

/// Waits up to `wait` for `lock`: whether it was taken.
fn take_within(lock: &File, path: &Path, wait: Duration) -> Result<bool> {
    let until = Instant::now() + wait;
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(true),
            Err(TryLockError::WouldBlock) if Instant::now() < until => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(TryLockError::WouldBlock) => return Ok(false),
            Err(TryLockError::Error(e)) => {
                return Err(e).with_context(|| format!("cannot lock {}", path.display()));
            }
        }
    }
}

/// The repo argument of a listener's command line, from `ps`'s `comm` (argv0 in full) and
/// `args` (every argument after it, joined by spaces): `Some` only when argv0's file name is
/// `tower` and the arguments are exactly `lead wait` (`Some(None)`: a waiter for every repo
/// its lead leads), `lead wait <one word>`, or `lead stream <one word>`.
/// That command is gone, but a stream started by an older tower can outlive the
/// upgrade, holding the lock (one orphaned by a Claude Code that went away lingers until
/// its next post): a new waiter must still stop it, not refuse the lock and leave the lead
/// deaf.
fn listener_argument<'a>(comm: &str, args: &'a str) -> Option<Option<&'a str>> {
    let comm = comm.trim_end();
    if Path::new(comm).file_name()? != "tower" {
        return None;
    }
    match args
        .trim_end()
        .strip_prefix(comm)?
        .split_whitespace()
        .collect::<Vec<_>>()[..]
    {
        ["lead", "wait"] => Some(None),
        ["lead", "wait" | "stream", repo] => Some(Some(repo)),
        _ => None,
    }
}

/// One `ps -o <field>= -p <pid>` value, if the process exists.
fn ps(field: &str, pid: i32) -> Option<String> {
    let out = std::process::Command::new("ps")
        .args(["-o", &format!("{field}="), "-p", &pid.to_string()])
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Whether process `pid` is a listener (a `tower lead wait`, or a stream left by an older
/// tower) for `repo` on this board, by its command line (`listener_argument`), its repo
/// argument (`R<n>` or a milestone of it) read on the board, so a process id left in the
/// lock file by a listener long gone, and reused since, is never signalled. A `tower lead
/// wait` with no repo names none to read: it covers every repo its lead leads, so it counts
/// for any lock that names it.
fn is_listener(pid: i32, db: &Path, repo: RepoId) -> bool {
    let (Some(comm), Some(args)) = (ps("comm", pid), ps("args", pid)) else {
        return false;
    };
    let of = match listener_argument(&comm, &args) {
        Some(None) => return true,
        Some(Some(of)) => of.parse::<RepoOf>().ok(),
        None => None,
    };
    let Some(of) = of else {
        return false;
    };
    Store::open_read_only(db)
        .and_then(|mut store| store.lead(of))
        .is_ok_and(|(_, r)| r == repo)
}

/// A stream's lock: the lock file held, its process id in it. Dropping it empties the file
/// and then lets go of the lock, so a stream that ends leaves no process id behind. It lets
/// go explicitly, not by closing the file: a child forked meanwhile by any thread shares
/// the open file, and so the lock, until it execs, and a close leaves the lock held until
/// that child's copy closes too.
struct Held(File);

impl Drop for Held {
    fn drop(&mut self) {
        let _ = self.0.set_len(0);
        // Should it fail, closing the file still lets go, as it always has.
        let _ = self.0.unlock();
    }
}

/// Takes `repo`'s listener lock, newest wins: when another listener (a waiter, or a stream
/// left by an older tower) for `repo` holds it, stops that one (SIGTERM, then SIGKILL if it has not let go within
/// `STOP_WAIT`, by the process id in the lock file) and takes it. Writes this process's id
/// in the file. Refuses a lock held by anything that is not a listener for `repo` on this
/// board (`is_listener`).
fn take_lock(db: &Path, repo: RepoId) -> Result<Held> {
    let path = lock_path(db, repo);
    let mut lock = open_lock(&path)?;
    if !take_within(&lock, &path, PROBE_WAIT)? {
        let mut held = String::new();
        std::io::Read::read_to_string(&mut lock, &mut held)
            .with_context(|| format!("cannot read {}", path.display()))?;
        let pid = (held.trim().parse::<i32>().ok()).filter(|&p| p > 0 && is_listener(p, db, repo));
        let Some(pid) = pid else {
            bail!(
                "{} is locked by something that is not a board listener for {repo} (it names \
                 process {:?})",
                path.display(),
                held.trim()
            );
        };
        use nix::sys::signal::{Signal, kill};
        let pid_of = nix::unistd::Pid::from_raw(pid);
        // Gone between the look and the signal is as good as stopped.
        let _ = kill(pid_of, Signal::SIGTERM);
        if !take_within(&lock, &path, STOP_WAIT)? {
            // An old stream stuck writing to a reader that stopped reading cannot see the
            // request.
            let _ = kill(pid_of, Signal::SIGKILL);
            if !take_within(&lock, &path, STOP_WAIT)? {
                bail!("the board listener for {repo} (process {pid}) did not stop when asked");
            }
        }
        eprintln!("stopped the earlier board listener for {repo} (process {pid})");
    }
    // Taken: from here every way out lets go through `Held`, emptied and then unlocked.
    let mut taken = Held(lock);
    (taken.0.set_len(0))
        .and_then(|()| std::io::Seek::rewind(&mut taken.0))
        .and_then(|()| writeln!(taken.0, "{}", std::process::id()))
        .with_context(|| format!("cannot write {}", path.display()))?;
    Ok(taken)
}

/// What a board waiter covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cover {
    /// Every repo the lead with this home repo leads, re-read on every look, so a join or a
    /// leave needs no re-arm: `tower lead wait`.
    Lead(RepoId),
    /// One repo's board: `tower lead wait R1`.
    Repo(RepoId),
}

/// How a board waiter ends (`wait`), each with the one line it prints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Waited {
    /// Posts are unread: how many, on each board that has any.
    Unread(Vec<(RepoId, usize)>),
    /// Its repo (its lead's home repo, for a waiter of every repo) was removed from the
    /// board.
    Removed,
    /// Its repo has no lead any more: the lead was taken off the board (`tower lead
    /// remove`), or left a repo it joined (`tower lead leave`).
    NoLead,
    /// It was asked to stop: a newer waiter or stream took one of its locks, or a signal.
    Stopped,
}

impl Waited {
    /// The line the waiter of `cover` prints as it ends, for the lead to act on.
    pub fn line(&self, cover: Cover) -> String {
        let (repo, every) = match cover {
            Cover::Lead(home) => (home, true),
            Cover::Repo(repo) => (repo, false),
        };
        match self {
            Waited::Unread(boards) => {
                let n: usize = boards.iter().map(|(_, n)| n).sum();
                let (s, them) = if n == 1 { ("", "it") } else { ("s", "them") };
                let on: Vec<RepoId> = boards.iter().map(|(r, _)| *r).collect();
                let boards = if on.len() == 1 { "board" } else { "boards" };
                let read = if every {
                    "tower lead unread".to_string()
                } else {
                    format!("tower lead unread {repo}")
                };
                format!(
                    "control-tower: {n} unread post{s} on the {boards} of {}: read {them} with \
                     {read}, then arm this waiter again.",
                    in_words(&on)
                )
            }
            Waited::Removed => format!(
                "control-tower: {repo} was removed from the board (tower repo remove); this \
                 waiter ends, so do not arm it again."
            ),
            Waited::NoLead => format!(
                "control-tower: {repo} has no lead any more (tower lead remove, or tower lead \
                 leave for a repo it joined); this waiter ends, so do not arm it again."
            ),
            Waited::Stopped if every => "control-tower: this board waiter was stopped (a newer \
                 one took over a board it covers, or it was asked to stop); tower lead unread \
                 says whether one runs."
                .to_string(),
            Waited::Stopped => format!(
                "control-tower: this board waiter for {repo} was stopped (a newer one took \
                 over, or it was asked to stop); tower lead unread {repo} says whether one runs."
            ),
        }
    }
}

/// `tower lead wait`: holds the listener lock of every repo it covers (`Cover`: one repo, or
/// every repo its lead leads) until a post on one of their boards is unread
/// (`Store::unread_count`), looking every `LOOK_EVERY`, then lets go, prints one line
/// (`Waited::line`) and ends. One waiter holds each repo's lock (spec 3b): each look it
/// reads the repos it covers afresh, takes the lock of one newly among them (`take_lock`,
/// stopping any earlier waiter or stream that holds it) and lets go of one no longer among
/// them, deleting its lock file when nobody leads that repo now (a leave). It tells nothing
/// and moves no cursor: the lead reads with `tower lead unread`. Posts already unread end it
/// at once, so a post that lands while no waiter runs is never skipped. A progress post is
/// never unread, so it never ends a waiter (#187). Asked to stop (SIGTERM, SIGINT, SIGHUP),
/// it lets go and ends; its repo removed from the board, or its lead taken off it, it
/// deletes its lock files and ends. Every end is exit 0 with its line: Claude Code wakes the
/// lead on any end, and the lead's next step is the same, `tower lead unread`.
pub fn wait(db: &Path, cover: Cover) -> Result<Waited> {
    let stop = Arc::new(AtomicBool::new(false));
    for sig in [SIGTERM, SIGINT, SIGHUP] {
        signal_hook::flag::register(sig, Arc::clone(&stop))
            .context("cannot listen for a request to stop")?;
    }
    let (of, every) = match cover {
        Cover::Lead(home) => (home, true),
        Cover::Repo(repo) => (repo, false),
    };
    let mut store = Store::open(db)?;
    // The locks it holds, each with its repo.
    let mut held: Vec<(RepoId, Held)> = Vec::new();
    // Its repo gone, or its lead: held, so no other listener runs for them, and their lock
    // files go with them.
    let forget = |held: &mut Vec<(RepoId, Held)>| -> Result<()> {
        for (repo, lock) in held.drain(..) {
            delete_lock(&lock_path(db, repo))?;
            drop(lock);
        }
        Ok(())
    };
    let ended = loop {
        if !store.has_repo(of)? {
            forget(&mut held)?;
            break Waited::Removed;
        }
        // Only a lead that is not there ends it so: a board it cannot read is an error,
        // and the waiter ends with it (a non-zero exit, whose output the lead reads).
        let Some(led) = store.repos_led(of)? else {
            forget(&mut held)?;
            break Waited::NoLead;
        };
        let covers = if every { led.clone() } else { vec![of] };
        // A repo its lead left: its lock is let go, and its file goes while nobody leads it.
        let (keep, left): (Vec<_>, Vec<_>) =
            (held.into_iter()).partition(|(repo, _)| covers.contains(repo));
        held = keep;
        for (repo, lock) in left {
            if !store.has_lead(repo)? {
                delete_lock(&lock_path(db, repo))?;
            }
            drop(lock);
        }
        let mut took = false;
        for &repo in &covers {
            if !held.iter().any(|(h, _)| *h == repo) {
                held.push((repo, take_lock(db, repo)?));
                took = true;
            }
        }
        // Armed, once every repo its lead leads has its lock held (by this waiter or
        // another): the turns the lead ended so far are the watch's baseline, so a turn the
        // Stop hook counted just before this waiter took a lock never raises. A waiter for
        // one repo of several never arms the lead by itself.
        if took && unheld(db, &led)?.is_empty() {
            store.lead_waiter_armed(of)?;
        }
        let mut unread = Vec::new();
        for &repo in &covers {
            let n = store.unread_count(repo)?;
            if n > 0 {
                unread.push((repo, n));
            }
        }
        if !unread.is_empty() {
            break Waited::Unread(unread);
        }
        let until = Instant::now() + LOOK_EVERY;
        while !stop.load(Ordering::Relaxed) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
        }
        if stop.load(Ordering::Relaxed) {
            break Waited::Stopped;
        }
    };
    // Let go before the line, so a lead that reads it and re-arms at once finds no lock held
    // by a waiter that is ending.
    drop(held);
    println!("{}", ended.line(cover));
    Ok(ended)
}

/// `tower lead unread`: prints one line per unread post on `repo`'s board (`line`) to
/// `out` and tells them (`Store::tell_lead`: the cursor moves only once they are written).
/// Then, when a listener for the repo already runs (`listening`), one line saying so, so a
/// lead woken by a waiter that a newer one stopped does not arm another. Prints nothing when
/// nothing is unread and no listener runs: the lead's next step is to arm its waiter.
pub fn unread(store: &mut Store, db: &Path, repo: RepoId, out: &mut impl Write) -> Result<()> {
    // A lead of several repos has its lines name their board, whichever form it reads by.
    let several = (store.repos_led(repo)?).is_some_and(|repos| repos.len() > 1);
    store.tell_lead(repo, |posts| {
        for post in posts {
            writeln!(out, "{}", line(post, several))?;
        }
        out.flush()?;
        Ok(())
    })?;
    if listening(db, repo)? {
        writeln!(
            out,
            "control-tower: a board waiter for {repo} is already running, so do not arm another."
        )?;
    }
    Ok(())
}

/// `tower lead unread` with no repo, for the lead whose home repo is `home`: one line per
/// unread post on the board of every repo it leads, home first (`line`, which names each
/// line's board for a lead of several repos and marks a post outside its piece on a joined
/// repo), each board's posts told once its lines are written.
/// Then one line on its waiter: that it runs, when every repo's lock is held, or which repos
/// have none when only some are; nothing when no lock is held, as the lead's next step is
/// to arm it.
pub fn unread_all(store: &mut Store, db: &Path, home: RepoId, out: &mut impl Write) -> Result<()> {
    let repos = store.lead_repos(RepoOf::Repo(home))?.repos();
    let several = repos.len() > 1;
    for &repo in &repos {
        store.tell_lead(repo, |posts| {
            for post in posts {
                writeln!(out, "{}", line(post, several))?;
            }
            out.flush()?;
            Ok(())
        })?;
    }
    let open = unheld(db, &repos)?;
    if open.is_empty() {
        writeln!(
            out,
            "control-tower: your board waiter is already running for {}, so do not arm another.",
            in_words(&repos)
        )?;
    } else if open.len() < repos.len() {
        writeln!(
            out,
            "control-tower: no board waiter runs for {}: arm tower lead wait, with no repo, \
             which covers every repo you lead.",
            in_words(&open)
        )?;
    }
    Ok(())
}

/// What Claude Code passes a Stop hook on stdin, as far as this reads it.
#[derive(Deserialize)]
struct HookInput {
    session_id: String,
}

/// What Claude Code passes a StopFailure hook on stdin, as far as this reads it: the
/// session, and `last_assistant_message`, the text of the API error the turn ended on, as
/// Claude Code shows it (absent when it has none). Claude Code also passes `error`, a kind
/// such as `rate_limit`, which says less: two different errors can share a kind.
#[derive(Deserialize)]
struct FailureInput {
    session_id: String,
    last_assistant_message: Option<String>,
}

/// `tower lead hook`: given the Stop hook's JSON `input`, the hook's reply to print, or
/// `None` to let the turn end. Only the Claude session a lead attached is held, and only
/// while posts on the board of any repo it leads are unread: the reply blocks the stop,
/// naming them, and they count as told, so it blocks once per batch and never loops. A waiter
/// runs for the lead when every repo it leads has its lock held (`unheld`). A stop of that session that
/// ends its turn (nothing to hold it for) with no waiter running counts as a turn ended
/// without one (`Store::lead_turn_ended`), for the watch; a turn ended while the waiter
/// runs, and a stop held for posts, which goes on, are not counted. The session is looked up on
/// the board opened read only, so a stop never waits long on a writer and the board is
/// opened to write only for a lead. A board that does not exist yet holds no lead, so it
/// passes without making one.
pub fn hook(db: &Path, input: &str) -> Result<Option<String>> {
    let input: HookInput = serde_json::from_str(input)
        .context("the Stop hook's input is not what Claude Code sends")?;
    if !db.exists() {
        return Ok(None);
    }
    // Every session's every stop looks here: read only (never waiting long on a writer),
    // and the board opened to write only for a lead's session.
    let Some(home) = Store::open_read_only(db)?.lead_of_session(&input.session_id)? else {
        return Ok(None);
    };
    let mut store = Store::open(db)?;
    let repos = store.lead_repos(RepoOf::Repo(home))?.repos();
    // One waiter holds every repo's lock: with any not held, the lead is not listening.
    let open = unheld(db, &repos)?;
    let waiting = open.is_empty();
    // The posts it names, `HOOK_NAMES` at most over every board, and how many more are
    // unread: those are not told, so they stay unread for `tower lead unread` and the next
    // stop. `on` is each board with unread posts.
    let mut unread: Vec<Post> = Vec::new();
    let (mut more, mut on) = (0, Vec::new());
    for &repo in &repos {
        let room = HOOK_NAMES - unread.len();
        let told = store.tell_lead_most(repo, room, |posts| {
            unread.extend_from_slice(posts);
            Ok(())
        });
        match told {
            Ok((told, left)) => {
                more += left;
                if told + left > 0 {
                    on.push(repo);
                }
            }
            // Nothing told yet: nothing a failure could lose.
            Err(e) if unread.is_empty() => return Err(e),
            // The boards read so far are told: their posts are named, never dropped.
            Err(e) => {
                eprintln!("tower lead hook: could not read the board of {repo}: {e:#}");
                break;
            }
        }
    }
    if unread.is_empty() {
        // The turn ends, with nothing told that a failed count could lose.
        // Asked again inside the count's own write: a waiter whose lock lands meanwhile is
        // seen, or writes its baseline after the count (`Store::lead_turn_ended`).
        if !waiting {
            store.lead_turn_ended(home, &input.session_id, None, || {
                Ok(unheld(db, &repos)?.is_empty())
            })?;
        }
        return Ok(None);
    }
    let reason = hook_reason(&repos, &on, &unread, more, &open);
    Ok(Some(
        serde_json::json!({"decision": "block", "reason": reason}).to_string(),
    ))
}

/// `tower lead hook` for a StopFailure: given the hook's JSON `input`, a turn that ended
/// on an API error (a rate limit, an overload, the output limit), for which Claude Code runs
/// no Stop hook. For the Claude session a lead attached, with no waiter holding every repo
/// it leads, it counts as a turn ended without one (`Store::lead_turn_ended`), as a Stop
/// that lets the turn end does, with the error's text, so the watch can tell leads stopped
/// by one error. It never tells: Claude Code ignores this hook's output, so a telling would
/// move the cursor past posts nobody saw. Any other session, and a board that does not
/// exist, passes.
pub fn turn_failed(db: &Path, input: &str) -> Result<()> {
    let input: FailureInput = serde_json::from_str(input)
        .context("the StopFailure hook's input is not what Claude Code sends")?;
    if !db.exists() {
        return Ok(());
    }
    let mut store = Store::open_read_only(db)?;
    let Some(home) = store.lead_of_session(&input.session_id)? else {
        return Ok(());
    };
    let repos = store.lead_repos(RepoOf::Repo(home))?.repos();
    if !unheld(db, &repos)?.is_empty() {
        let error = (input.last_assistant_message.as_deref())
            .map(str::trim)
            .filter(|e| !e.is_empty());
        Store::open(db)?.lead_turn_ended(home, &input.session_id, error, || {
            Ok(unheld(db, &repos)?.is_empty())
        })?;
    }
    Ok(())
}

/// What Claude Code passes a SessionStart hook on stdin, as far as this reads it: the
/// session's id, why it started (`startup`, `resume`, `clear`, `compact` or `fork`) and its
/// name (`session_title`, absent for a session with none).
#[derive(Deserialize)]
struct StartInput {
    session_id: String,
    source: Option<String>,
    session_title: Option<String>,
}

/// How many times a SessionStart asks `claude agents --json` for a session it does not
/// list yet, `LISTED_WAIT` apart: a starting session is usually, not always, listed by
/// the time its hook runs. Each ask is bounded by
/// `LISTED_ASK`, so every ask and wait together stay under the hook's 30 s (hooks.json).
const LISTED_TRIES: u32 = 4;
const LISTED_WAIT: Duration = Duration::from_millis(500);
pub const LISTED_ASK: Duration = Duration::from_secs(5);

/// `tower lead hook` for a SessionStart: given the hook's JSON `input`, the reply to
/// print (context for the session), or `None` to say nothing. A session named as a lead's
/// registered session (ignoring case) is attached, as `tower lead attach` would: `agents`
/// gives `claude agents --json`, asked again up to `LISTED_TRIES` times while it does not
/// list the session yet, and the session must be listed under that name. It is then told,
/// by `source`, how to resume leading. The lead skill cannot be invoked by the model
/// (`disable-model-invocation`: the owner starts it), so a session with no conversation is
/// told to arm its board waiter itself, so it is never deaf, and to ask the owner for the
/// skill:
/// - `startup`: to arm its board waiter, and ask the owner to run `/control-tower:lead <R>`
///   (which arms its forge waiter too);
/// - `clear` (no conversation, but background commands outlive it, as they do a
///   compaction): while its board waiter runs, that its waiters still run, not to arm them
///   again, and to ask the owner for the skill if it needs it again; else as `startup`;
/// - `compact` (its conversation is a summary, which keeps the work but not its rules):
///   what to re-read (the lead skill at `skill`, the lead skill's file, when given; its
///   repo's `SDLC.md` when the checkout has one), its board's state as `compacted` gives it,
///   and that its waiters still run, not to arm them again, or how to arm them when its
///   board waiter does not run;
/// - `resume`, `fork` and anything else: to read and arm its board waiter and its forge
///   waiter, which ended with the old session (its conversation still holds the skill).
///
/// A session with no name, or one no lead is registered under, passes before `claude` is
/// asked or the board opened to write, so every other session's start is cheap. So does a
/// board that does not exist. On a `startup`, `resume`, `fork` or another source, a lead's
/// attached session that is still running keeps its attachment: a second session under
/// the same name (a fork, or a second `claude -n`, a separate process `claude agents
/// --json` lists beside it) is told it is not the attached one, so two sessions never take
/// turns as the lead. A `/clear` and a compaction are the same process going on, so they
/// attach whatever the list says of the old id. A session that attaches under a name or
/// session a post cannot mention whole is also told how to rename (`board::rename_notice`,
/// #184), and `outside`, the terminal module's notice for a session outside its terminal, when given:
/// after the rest. Errors (a
/// board needing `tower upgrade`, `claude` failing) are the caller's to keep quiet: a hook
/// can never stop a session from starting.
pub fn session_start(
    db: &Path,
    input: &str,
    outside: Option<&str>,
    skill: Option<&Path>,
    mut agents: impl FnMut() -> Result<String>,
) -> Result<Option<String>> {
    let input: StartInput = serde_json::from_str(input)
        .context("the SessionStart hook's input is not what Claude Code sends")?;
    let Some(title) = (input.session_title.as_deref())
        .map(str::trim)
        .filter(|t| !t.is_empty())
    else {
        return Ok(None);
    };
    if !db.exists() {
        return Ok(None);
    }
    let Some((repo, lead, attached)) = Store::open_read_only(db)?.lead_named(title)? else {
        return Ok(None);
    };
    let mut json = agents()?;
    for _ in 1..LISTED_TRIES {
        if crate::deliver::listed(&json, &input.session_id)? {
            break;
        }
        std::thread::sleep(LISTED_WAIT);
        json = agents()?;
    }
    crate::deliver::check_asker(&json, &input.session_id, &lead, repo)?;
    let source = input.source.as_deref();
    let same_process = matches!(source, Some("clear" | "compact"));
    if !same_process
        && let Some(old) = attached.filter(|old| *old != input.session_id)
        && crate::deliver::listed(&json, &old)?
    {
        return Ok(Some(start_context(&format!(
            "control-tower: this session is named {}, the session of {}, the lead of {repo}, \
             but the lead's attached Claude session {old} is still running, so this one is \
             not attached: do not arm the lead's board waiter here.",
            lead.session, lead.name
        ))));
    }
    let mut store = Store::open(db)?;
    store.attach_lead(repo, &input.session_id)?;
    let led = store.lead_repos(RepoOf::Repo(repo))?;
    let repos = led.repos();
    // A lead of one repo names it, as it always has; a lead of several runs the forms with
    // no repo, which cover every repo it leads.
    let (of, unread, wait) = match repos.as_slice() {
        [_] => (
            repo.to_string(),
            format!("tower lead unread {repo}"),
            format!("tower lead wait {repo}"),
        ),
        _ => (
            in_words(&repos),
            "tower lead unread".to_string(),
            "tower lead wait".to_string(),
        ),
    };
    let resume = format!(
        "control-tower: re-attached as {}, the lead of {of}; your waiters ended with the \
         old session. Run {unread}, then {wait} with Bash \
         run_in_background, and arm your forge waiter (lead skill, New issues and idle).",
        lead.name
    );
    let fresh = format!(
        "control-tower: this session is {}, the lead of {of}, and is attached. Arm your \
         board waiter now: run {unread}, then {wait} with Bash \
         run_in_background. The lead skill is started by the owner: ask them to run \
         /control-tower:lead {repo} to resume leading {repo} (it arms your forge waiter).",
        lead.name
    );
    // Background commands outlive a compaction and a /clear: its waiters may still run.
    let waiting = same_process && unheld(db, &repos)?.is_empty();
    let mut text = match (source, waiting) {
        (Some("compact"), _) => compacted(&mut store, &led, skill, &json, waiting)?,
        (Some("clear"), true) => format!(
            "control-tower: this session is {}, the lead of {of}, and is attached again \
             after /clear. Your board waiter and forge waiter still run (background commands \
             outlive /clear), so do not arm them again. If you need the lead skill again, ask \
             the owner to run /control-tower:lead {repo}.",
            lead.name
        ),
        (Some("startup" | "clear"), _) => fresh,
        _ => resume,
    };
    if let Some(joined) = joined_brief(&led) {
        text.push('\n');
        text.push_str(&joined);
    }
    if let Some(notice) = crate::board::rename_notice(&lead, repo) {
        text.push('\n');
        text.push_str(&notice);
    }
    if let Some(notice) = outside {
        text.push('\n');
        text.push_str(notice);
    }
    Ok(Some(start_context(&text)))
}

/// The rules of a joined repo, as the re-brief says them (spec 3b, "In a joined repo").
const JOINED_RULES: &str = "In a joined repo you work only the piece's milestones: you may \
    file, label and pick up issues linked to them or found while working them, but you do \
    not triage or pick up the rest of its backlog, and open no Backlog order thread there. A \
    post or flag there outside the piece (tower lead unread marks it) goes to the owner once \
    and is not worked. Merges and releases follow that repo's own grant, quoted before use. \
    Commands name their repo (gh -R, git -C); keep one forge waiter per joined repo, armed \
    from that repo's main checkout, and start its workers on its main checkout. A thread you \
    open by your session name goes on your home board; on a joined repo open threads about \
    the piece's tasks and milestones only. You are the only session that writes to the owner \
    about every repo you lead.";

/// What a lead with joined repos is told of them when its session starts: its home repo,
/// each joined repo with its piece's milestones, and the joined-repo rules. `None` for a
/// lead of one repo.
fn joined_brief(led: &LeadRepos) -> Option<String> {
    if led.joined.is_empty() {
        return None;
    }
    let joined: Vec<String> = (led.joined.iter())
        .map(|j| format!("{} for {}", j.repo, in_words(&j.piece)))
        .collect();
    Some(format!(
        "You lead {}, your home repo, whole, and joined {}. {JOINED_RULES}",
        led.home,
        joined.join("; ")
    ))
}

/// What the lead `led` is told after a compaction: what to re-read, by `skill`
/// (the lead skill's file, when known) and its home checkout's `SDLC.md` (when it has one);
/// its board now, its home repo's whole and, for each repo it joined, its piece's: open
/// milestones, its in-progress tasks (at most `COMPACT_TASKS` a repo, the rest
/// counted, with the command that shows each place holding one), each blocked or in
/// progress, with its assignee, live when `agents` (`claude agents --json`) lists a
/// session of that name, and its PR; its live workers (who posted on its open threads and
/// is listed, the lead aside, at most `COMPACT_TASKS`, the rest counted); and its unread
/// posts, counted over every repo and never told, so the lead still reads them; then its
/// waiters: still running when `waiting`, else how to arm them.
fn compacted(
    store: &mut Store,
    led: &LeadRepos,
    skill: Option<&Path>,
    agents: &str,
    waiting: bool,
) -> Result<String> {
    let (repo, lead) = (led.home, &led.lead);
    let repos = led.repos();
    let many = repos.len() > 1;
    let board = store.load()?;
    let checkout = board.repo(repo).and_then(|r| r.path.as_deref());
    let place = match checkout {
        Some(path) => format!("{repo} ({path})"),
        None => repo.to_string(),
    };
    let place = match repos.get(1..) {
        Some(joined) if many => format!("{place}, and of {} it joined", in_words(joined)),
        _ => place,
    };
    let skill = match skill {
        Some(path) => path.display().to_string(),
        None => "skills/lead/SKILL.md in the control-tower plugin".to_string(),
    };
    let sdlc = checkout
        .map(|path| Path::new(path).join("SDLC.md"))
        .filter(|path| path.is_file());
    let sdlc = match sdlc {
        Some(path) => format!("the repo's SDLC ({})", path.display()),
        None => "the repo's SDLC, if it has one".to_string(),
    };
    let sdlc = if many {
        format!("{sdlc}, and each joined repo's own")
    } else {
        sdlc
    };
    let mut text = format!(
        "control-tower: your context was just compacted; you are {}, the lead of {place}, \
         still attached. The summary keeps the work, not your rules: before you go on, \
         re-read the lead skill's Who you are table and Principles ({skill}), {sdlc}, the \
         standing context of each open milestone (tower milestone show), and your memory.",
        lead.name
    );
    // Home is led whole; a joined repo only for its piece's milestones.
    let pieces = (std::iter::once((repo, None))).chain(
        led.joined
            .iter()
            .map(|j| (j.repo, Some(j.piece.as_slice()))),
    );
    for (repo, piece) in pieces {
        let active =
            || (board.active_of(Some(repo))).filter(|m| piece.is_none_or(|p| p.contains(&m.id)));
        text.push_str(&match piece {
            None => format!("\nBoard of {repo} now:"),
            Some(piece) => format!(
                "\nBoard of {repo} now, your piece there ({}):",
                in_words(piece)
            ),
        });
        let open: Vec<String> = active().map(|m| format!("{} {}", m.id, m.title)).collect();
        text.push_str("\n- open milestones: ");
        text.push_str(&if open.is_empty() {
            "none".to_string()
        } else {
            open.join(", ")
        });
        // Each task with the command that shows it: its milestone's, or the repo's for a
        // standalone task.
        // A Done milestone's tasks are all Done, so the active milestones hold every task in
        // progress.
        let standalone = (board.standalone_of(Some(repo))).filter(|_| piece.is_none());
        let tasks: Vec<_> = active()
            .flat_map(|m| (m.tasks.iter()).map(|t| (t, format!("tower milestone show {}", m.id))))
            .chain(standalone.map(|t| (t, format!("tower repo show {repo}"))))
            .filter(|(t, _)| t.stage == Stage::InProgress)
            .collect();
        if tasks.is_empty() {
            text.push_str("\n- no task in progress");
        }
        for (task, _) in tasks.iter().take(COMPACT_TASKS) {
            let who = match task.details.assignee.as_deref() {
                Some(name) if crate::deliver::named(agents, name)? => format!("{name} (live)"),
                Some(name) => format!("{name} (gone)"),
                None => "unassigned".to_string(),
            };
            let pr = match task.details.mr.as_deref() {
                Some(mr) => format!("PR {mr}"),
                None => "no PR".to_string(),
            };
            let stage = match task.details.blocked {
                Some(_) => "blocked",
                None => "in progress",
            };
            text.push_str(&format!(
                "\n- {} {}: {stage}, {who}, {pr}",
                task.id, task.title
            ));
        }
        if let Some(hidden) = tasks.get(COMPACT_TASKS..).filter(|h| !h.is_empty()) {
            let mut shows: Vec<&str> = Vec::new();
            for (_, show) in hidden {
                if !shows.contains(&show.as_str()) {
                    shows.push(show);
                }
            }
            text.push_str(&format!(
                "\n- and {} more: {}",
                hidden.len(),
                shows.join(", ")
            ));
        }
    }
    // Who else is working: everyone who posted on its repos' open threads whom `claude
    // agents --json` lists, the lead aside, each once, ignoring case.
    let is_lead = |name: &str| {
        name.eq_ignore_ascii_case(&lead.name) || name.eq_ignore_ascii_case(&lead.session)
    };
    let mut live: Vec<&str> = Vec::new();
    for thread in (repos.iter())
        .filter_map(|r| board.repo(*r))
        .flat_map(|r| &r.threads)
        .filter(|t| t.resolved.is_none())
    {
        for author in &thread.authors {
            if !is_lead(author)
                && !live.iter().any(|l| l.eq_ignore_ascii_case(author))
                && crate::deliver::named(agents, author)?
            {
                live.push(author);
            }
        }
    }
    if !live.is_empty() {
        // Of every board, so its own line for a lead of several, under no one board.
        text.push_str(if many {
            "\nLive workers on your boards: "
        } else {
            "\n- live workers: "
        });
        text.push_str(&live[..live.len().min(COMPACT_TASKS)].join(", "));
        if live.len() > COMPACT_TASKS {
            text.push_str(&format!(" and {} more", live.len() - COMPACT_TASKS));
        }
    }
    let (unread, wait) = if many {
        (
            "tower lead unread".to_string(),
            "tower lead wait".to_string(),
        )
    } else {
        (
            format!("tower lead unread {repo}"),
            format!("tower lead wait {repo}"),
        )
    };
    let (mut n, mut on) = (0, Vec::new());
    for &repo in &repos {
        let here = store.unread_count(repo)?;
        n += here;
        if here > 0 {
            on.push(format!("{here} on {repo}"));
        }
    }
    // A lead of several repos reads the total on its own line, after every board, with
    // each board's share: as a bullet it would read as the last board's.
    let (label, on) = if many {
        ("\nUnread on your boards", format!(" ({})", on.join(", ")))
    } else {
        ("\n- unread", String::new())
    };
    text.push_str(&match n {
        0 => format!("{label}: none"),
        1 => format!("{label}: 1 post{on}, read it with {unread}"),
        n => format!("{label}: {n} posts{on}, read them with {unread}"),
    });
    text.push('\n');
    text.push_str(&if waiting {
        "Your board waiter and forge waiter still run (background commands outlive a \
         compaction): do not arm them again."
            .to_string()
    } else {
        format!(
            "Your board waiter is not running: run {unread}, then {wait} with Bash \
             run_in_background, and arm your forge waiter again if it \
             ended (lead skill, New issues and idle)."
        )
    });
    Ok(text)
}

/// A SessionStart hook's reply adding `text` to the session's context.
fn start_context(text: &str) -> String {
    serde_json::json!({
        "hookSpecificOutput": {"hookEventName": "SessionStart", "additionalContext": text}
    })
    .to_string()
}

/// Why a Stop hook holds the lead of `repos` (home first): its unread posts on the boards
/// `on`, the `posts` it names one line each (`HOOK_NAMES` at most) and how many `more` it
/// does not name, which stay unread; and, when `open`, its repos with no listener, is not
/// empty, how to arm its board waiter: for its one repo, or, for a lead of several, with no
/// repo, naming the repos that have none.
fn hook_reason(
    repos: &[RepoId],
    on: &[RepoId],
    posts: &[Post],
    more: usize,
    open: &[RepoId],
) -> String {
    let several = repos.len() > 1;
    let n = posts.len() + more;
    let s = if n == 1 { "" } else { "s" };
    let boards = if on.len() == 1 { "board" } else { "boards" };
    let mut text = format!(
        "control-tower: {n} unread post{s} on the {boards} of {}. Read a thread with tower \
         thread show T<n>, answer on the board, then end the turn.",
        in_words(on)
    );
    for post in posts {
        text.push('\n');
        text.push_str(&line(post, several));
    }
    let (unread, wait) = match repos {
        [repo] => (
            format!("tower lead unread {repo}"),
            format!("tower lead wait {repo}"),
        ),
        _ => (
            "tower lead unread".to_string(),
            "tower lead wait, with no repo".to_string(),
        ),
    };
    if more > 0 {
        text.push_str(&format!(
            "\nand {more} more, still unread: read them with {unread}."
        ));
    }
    if !open.is_empty() {
        text.push_str(&match repos {
            [_] => format!(
                "\nYour board waiter is not running: arm it with {wait}, run with Bash \
                 run_in_background."
            ),
            // Only the repos with no waiter: one for another of its repos may be running.
            _ => format!(
                "\nYour board waiter does not cover {}: arm it with {wait}, run with Bash \
                 run_in_background.",
                in_words(open)
            ),
        });
    }
    text
}

/// What the lead check makes of a listed session's status, from the core's mapping
/// (`terminal::Status::listed`): a lead at a prompt, or one in a state this build does not
/// know, is nothing to judge by.
enum Status {
    Working,
    Idle,
    Unknown,
}

impl Status {
    fn of(listed: &Listed) -> Status {
        let status = listed.status.as_deref();
        match terminal::Status::listed(status, listed.waiting_for.as_deref()) {
            terminal::Status::Working => Status::Working,
            terminal::Status::Idle => Status::Idle,
            _ => Status::Unknown,
        }
    }
}

/// `claude agents --json` (`json`) as the lead check reads it: the core's reader
/// (`terminal::parse`).
fn read_listed(json: Result<String>) -> Result<Vec<Listed>> {
    terminal::parse(&json?).map_err(anyhow::Error::msg)
}

/// The watch's look at whether each registered lead is listening, at `now`: returns a line
/// per change and per failure. `agents` gives `claude agents --json`, asked at most once
/// and only when an attached lead has no waiter running, so a look where every lead
/// listens never runs claude. A list that cannot be read, or reads as nothing,
/// skips those leads for this look (one line for one that cannot be read).
/// `unheard` is the watch's own memory of when it first saw each lead with no attached
/// session and no listener (the grace before it says so, `NO_SESSION_GRACE`); a restart
/// of the watch starts the grace again, so it can only delay an item, never lose one.
pub fn check_leads(
    store: &mut Store,
    db: &Path,
    mut agents: impl FnMut() -> Result<String>,
    now: i64,
    unheard: &mut Unheard,
) -> Vec<String> {
    let mut listed: Option<Result<Vec<Listed>, String>> = None;
    let mut log = match check(store, db, &mut agents, &mut listed, now, unheard) {
        Ok(log) => log,
        Err(e) => vec![format!("could not check the leads are listening: {e:#}")],
    };
    if let Some(Err(e)) = listed {
        log.push(format!("could not check the leads are listening: {e}"));
    }
    log
}

fn check(
    store: &mut Store,
    db: &Path,
    agents: &mut impl FnMut() -> Result<String>,
    listed: &mut Option<Result<Vec<Listed>, String>>,
    now: i64,
    unheard: &mut Unheard,
) -> Result<Vec<String>> {
    // What this look says, a line or a lead found not listening, in lead order: the
    // episodes open after the look (`open_deaf`), so leads one error stopped are one item.
    let mut said: Vec<Said> = Vec::new();
    // The leads seen with no attached session and no listener in this look: every other
    // memory of one goes after it (a lead listening, attached, changed or taken off), so a
    // lead registered later starts its grace afresh.
    let mut seen: Vec<(RepoId, String)> = Vec::new();
    for lead in store.leads()? {
        // Judged per lead, by its home repo: it listens when one waiter holds the lock of
        // every repo it leads (spec 3b).
        let repo = lead.repo;
        let repos: Vec<RepoId> = (std::iter::once(repo))
            .chain(lead.joined.iter().copied())
            .collect();
        let of = in_words(&repos);
        let name = &lead.lead.name;
        let step = (|| -> Result<Option<Said>> {
            let open = unheld(db, &repos)?;
            // The lead is not listening, saying `why`, for the error its last turn ended
            // on, `cause`, if any.
            let deaf = |why: &'static str, cause: Option<String>| -> Result<Option<Said>> {
                Ok(Some(Said::Deaf(Deaf {
                    repo,
                    repos: repos.clone(),
                    open: open.clone(),
                    name: name.clone(),
                    why,
                    cause,
                })))
            };
            if open.is_empty() {
                // The count as the waiter runs is the baseline: a turn that ends after the
                // waiter ends, without re-arming, moves it, however soon after this look.
                if lead.deaf.is_none() && lead.quiet_turns == Some(lead.turns) {
                    return Ok(None);
                }
                let evidence =
                    format!("{name} is listening again: its board waiter for {of} runs.");
                let ended = store.lead_listening(repo, &evidence, now)?;
                return Ok(ended.map(|(t, shared)| {
                    let shared = shared.map_or(String::new(), |s| {
                        format!(", and {s}, the owner's item it was the last open in")
                    });
                    Said::Line(format!(
                        "{name}, the lead of {of}, listens again; resolved {t}{shared}"
                    ))
                }));
            }
            // A lead with no attached Claude session has no session to look for: once the
            // watch has seen it with no listener for `NO_SESSION_GRACE`, it is not
            // listening. The grace covers a lead between being registered (by the lead skill
            // or a dashboard start) and arming its waiter.
            let Some(session) = lead.claude_session.as_deref() else {
                let key = (repo, lead.lead.session.to_ascii_lowercase());
                let first = *unheard.entry(key.clone()).or_insert(now);
                seen.push(key);
                if now - first < NO_SESSION_GRACE {
                    return Ok(None);
                }
                return deaf(
                    "no Claude session is attached to it (tower lead attach)",
                    None,
                );
            };
            let sessions =
                listed.get_or_insert_with(|| read_listed(agents()).map_err(|e| format!("{e:#}")));
            // Unreadable: logged once by `check_leads`. A list that names no session id
            // (empty, or every entry odd) is likelier a glitch than every Claude session on
            // the machine gone, so it says nothing about anyone either.
            let Ok(sessions) = sessions else {
                return Ok(None);
            };
            if sessions.iter().all(|s| s.session_id.is_none()) {
                return Ok(None);
            }
            let found = (sessions.iter()).find(|s| s.session_id.as_deref() == Some(session));
            let (why, cause) = match found.map(Status::of) {
                None => ("its Claude session is gone", None),
                Some(Status::Idle) => {
                    // Idle with no listener is the gap between a waiter's end and the lead's
                    // re-arm until the lead has finished a turn without a waiter since the
                    // watch last saw the waiter running (or a waiter took its lock), or first
                    // saw it with none (idle or busy): a lead woken by its waiter's end
                    // re-arms in that turn, which the Stop hook then does not count. The hook
                    // counts every such turn, so one that starts and ends between two looks
                    // is counted too.
                    match lead.quiet_turns {
                        None => {
                            store.lead_quiet(repo, lead.turns)?;
                            return Ok(None);
                        }
                        Some(first) if first == lead.turns => return Ok(None),
                        // A turn that ended on an API error names it, the cause it shares
                        // with every lead and send that error stops.
                        Some(_) => (
                            "its Claude session finished a turn without one",
                            lead.turn_error.clone(),
                        ),
                    }
                }
                Some(Status::Working) => {
                    // Busy with no listener: recorded, so its next idle look, with the count
                    // moved, is a turn that finished without re-arming.
                    if lead.quiet_turns.is_none() {
                        store.lead_quiet(repo, lead.turns)?;
                    }
                    return Ok(None);
                }
                // Nothing to judge by.
                Some(Status::Unknown) => return Ok(None),
            };
            deaf(why, cause)
        })();
        match step {
            Ok(Some(one)) => said.push(one),
            Ok(None) => {}
            Err(e) => said.push(Said::Line(format!(
                "could not check {name}, the lead of {of}, is listening: {e:#}"
            ))),
        }
    }
    unheard.retain(|key, _| seen.contains(key));
    Ok(open_deaf(store, said, now))
}

/// What one lead's check says: a line for the log, or that the lead is not listening.
enum Said {
    Line(String),
    Deaf(Deaf),
}

/// A lead the look found not listening: its home repo, every repo it leads (home first),
/// those with no waiter, its name, why, and the API error its last turn ended on (`cause`),
/// if that is why.
struct Deaf {
    repo: RepoId,
    repos: Vec<RepoId>,
    open: Vec<RepoId>,
    name: String,
    why: &'static str,
    cause: Option<String>,
}

impl Deaf {
    /// The repos it leads, in words: "R1", or "R1, R2 and R3".
    fn of(&self) -> String {
        in_words(&self.repos)
    }

    /// What its "not listening" thread says, with no `@manager`: the owner's item adds it.
    /// One item for a lead of several repos, naming them (spec 3b).
    fn text(&self) -> String {
        let Deaf {
            repo, name, why, ..
        } = self;
        if self.repos.len() == 1 {
            return format!(
                "{name}, the lead of {repo}, is not listening: no board waiter runs and {why}, \
                 so posts on {repo} wait until it next looks. If a session leads {repo}, it \
                 arms one with tower lead wait {repo}, run with Bash run_in_background; if \
                 nobody leads {repo} any more, take the lead off with tower lead remove {repo}."
            );
        }
        let of = self.of();
        format!(
            "{name}, the lead of {of}, is not listening: no board waiter runs for {} and \
             {why}, so posts on {of} wait until it next looks. If a session leads them, it \
             arms one with tower lead wait, with no repo, run with Bash run_in_background, \
             which covers every repo it leads; if nobody leads them any more, the lead is \
             taken off with tower lead remove {repo}, once it has left each repo it joined \
             (tower lead leave).",
            in_words(&self.open)
        )
    }
}

/// Opens the "not listening" episode of each lead in `said` with none open, at `now`, and
/// returns the look's log, in lead order. Leads whose last turns ended on the same API
/// error are one write and, when more than one opens, one item for the owner naming each
/// (#146); any other lead's episode is its own item, as each always was.
fn open_deaf(store: &mut Store, said: Vec<Said>, now: i64) -> Vec<String> {
    let deaf: Vec<(usize, &Deaf)> = (said.iter().enumerate())
        .filter_map(|(i, s)| match s {
            Said::Deaf(d) => Some((i, d)),
            Said::Line(_) => None,
        })
        .collect();
    // The leads one write opens: those sharing a cause together, the rest alone.
    let mut groups: Vec<Vec<(usize, &Deaf)>> = Vec::new();
    for &(i, d) in &deaf {
        let with = (d.cause.as_ref())
            .and_then(|c| (groups.iter()).position(|g| g[0].1.cause.as_ref() == Some(c)));
        match with {
            Some(g) => groups[g].push((i, d)),
            None => groups.push(vec![(i, d)]),
        }
    }
    let mut lines: HashMap<usize, String> = HashMap::new();
    for group in &groups {
        let texts: Vec<(String, String)> = (group.iter())
            .map(|(_, d)| (format!("@manager {}", d.text()), d.text()))
            .collect();
        let leads: Vec<(RepoId, &str, &str)> = (group.iter().zip(&texts))
            .map(|((_, d), (item, plain))| (d.repo, item.as_str(), plain.as_str()))
            .collect();
        let shared = |opened: &[(usize, ThreadId)]| {
            let cause: String = (group[0].1.cause.as_deref().unwrap_or_default())
                .chars()
                .take(crate::deliver::WHY_CHARS)
                .collect();
            let named: Vec<String> = (opened.iter())
                .map(|&(i, t)| {
                    let d = group[i].1;
                    format!("{}, the lead of {} ({t})", d.name, d.of())
                })
                .collect();
            format!(
                "@manager one error stopped {} leads, so none of them is listening: \"{cause}\". \
                 Not listening: {}. Each one's thread says how to arm its waiter again; posts \
                 on its board wait until it next looks.",
                opened.len(),
                named.join("; ")
            )
        };
        match store.leads_deaf(&leads, now, shared) {
            Ok(opened) => {
                for (i, t) in opened {
                    let (at, d) = group[i];
                    let line = format!(
                        "{}, the lead of {}, is not listening ({}); told the owner in {t}",
                        d.name,
                        d.of(),
                        d.why
                    );
                    lines.insert(at, line);
                }
            }
            Err(e) => {
                for &(at, d) in group {
                    let line = format!(
                        "could not check {}, the lead of {}, is listening: {e:#}",
                        d.name,
                        d.of()
                    );
                    lines.insert(at, line);
                }
            }
        }
    }
    (said.into_iter().enumerate())
        .filter_map(|(i, s)| match s {
            Said::Line(line) => Some(line),
            Said::Deaf(_) => lines.remove(&i),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::{BoardOf, MilestoneId, TaskId, ThreadId};

    /// A temp board: M1 in R1 led by Catalogue (session cat-lead) with thread T1, M2 in R2 led
    /// by Other (session other-lead) with thread T2.
    fn board() -> (tempfile::TempDir, PathBuf, Store) {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("board.db");
        let mut store = Store::open(&db).unwrap();
        for (title, name, session) in [
            ("MVP", "Catalogue", "cat-lead"),
            ("Two", "Other", "other-lead"),
        ] {
            let m = store.add_milestone(title, "g", None).unwrap();
            store.lead_milestone(m, name, session, None).unwrap();
            store
                .open_thread(&BoardOf::Milestone(m), session, None, title, "opened")
                .unwrap();
        }
        (dir, db, store)
    }

    fn told(store: &mut Store, repo: i64) -> Vec<String> {
        let mut lines = Vec::new();
        store
            .tell_lead(RepoId(repo), |posts| {
                lines = posts.iter().map(|p| line(p, false)).collect();
                Ok(())
            })
            .unwrap();
        lines
    }

    fn post(thread: i64, author: &str, text: &str) -> Post {
        Post {
            id: 1,
            thread: ThreadId(thread),
            repo: RepoId(1),
            task: None,
            author: author.into(),
            text: text.into(),
            posted_at: 0,
            outside: false,
        }
    }

    /// A temp board where Catalogue (session cat-lead, Claude session sess-1) leads R1, its
    /// home repo, and joined R2 for M2 (M3, "Rest", is in R2 too and outside the piece) and
    /// R3 for M4. T1 is its own thread on R1; T2 and T3 are the "Lead joined" threads on R2
    /// and R3.
    fn joined_board() -> (tempfile::TempDir, PathBuf, Store) {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("board.db");
        let mut store = Store::open(&db).unwrap();
        store.exec_sql("INSERT INTO repo (path) VALUES (NULL), (NULL), (NULL)");
        for (title, repo) in [("MVP", 1), ("Piece", 2), ("Rest", 2), ("Third", 3)] {
            store.add_milestone(title, "g", Some(RepoId(repo))).unwrap();
        }
        store
            .add_lead(RepoOf::Repo(RepoId(1)), "Catalogue", "cat-lead", None)
            .unwrap();
        store.attach_lead(RepoId(1), "sess-1").unwrap();
        store
            .open_thread(&m(1), "cat-lead", None, "MVP", "opened")
            .unwrap();
        for (repo, piece) in [(2, 2), (3, 4)] {
            let said = Some("lead that piece too");
            store
                .join_lead(Some("sess-1"), RepoId(repo), &[MilestoneId(piece)], said)
                .unwrap();
        }
        (dir, db, store)
    }

    /// The board of milestone `n`.
    fn m(n: i64) -> BoardOf {
        BoardOf::Milestone(MilestoneId(n))
    }

    #[test]
    fn a_line_is_thread_task_author_and_first_words_on_one_line() {
        let mut p = post(3, "dev-2", "plan: short");
        p.task = Some(crate::board::TaskId(12));
        assert_eq!(line(&p, false), "[T3 #12] dev-2: plan: short");
        let long = "word ".repeat(40) + "\nbody that never shows";
        let got = line(&post(3, "dev-1", &long), false);
        assert_eq!(got, format!("[T3] dev-1: {}...", ["word"; 16].join(" ")));
        assert!(got.chars().count() <= FIRST_WORDS + 20, "{got}");
        // Nothing that drives a terminal, and no line break, from the text or the author.
        let evil = line(&post(1, "dev\n-1", "a\u{1b}[2Jb\r\nc\td"), false);
        assert_eq!(evil, "[T1] dev-1: a[2Jb c d");
        // One word longer than the cut is cut inside it.
        let one = line(&post(1, "x", &"y".repeat(200)), false);
        assert_eq!(one, format!("[T1] x: {}...", "y".repeat(FIRST_WORDS)));
        // For a lead of several repos every line names its board, and a post outside its
        // piece on a joined repo says so, and what to do with it.
        p.repo = RepoId(2);
        assert_eq!(line(&p, true), "[R2 T3 #12] dev-2: plan: short");
        let mut out = post(3, "dev-2", "who triages this?");
        (out.repo, out.outside) = (RepoId(2), true);
        assert_eq!(
            line(&out, true),
            "[R2 T3] dev-2: who triages this? (outside your piece: pass it to the owner once, \
             do not work it)"
        );
    }

    #[test]
    fn a_lead_is_told_each_post_on_its_board_once_never_its_own_or_another_boards() {
        let (_dir, _db, mut store) = board();
        // The openers came before nothing: each lead's own, so nothing is unread.
        assert!(!store.has_unread(RepoId(1)).unwrap());
        assert!(told(&mut store, 1).is_empty());
        store.post(ThreadId(1), "dev-1", "status: one").unwrap();
        store.post(ThreadId(1), "Cat-Lead", "copy").unwrap();
        store.post(ThreadId(1), "catalogue", "noted").unwrap();
        store.post(ThreadId(2), "dev-2", "on R2").unwrap();
        store.post(ThreadId(1), "manager", "approved").unwrap();
        assert!(store.has_unread(RepoId(1)).unwrap());
        assert_eq!(
            told(&mut store, 1),
            ["[T1] dev-1: status: one", "[T1] manager: approved"]
        );
        assert!(!store.has_unread(RepoId(1)).unwrap());
        assert!(told(&mut store, 1).is_empty(), "told twice");
        // R2's lead has its own cursor.
        assert_eq!(told(&mut store, 2), ["[T2] dev-2: on R2"]);
        store.post(ThreadId(1), "dev-1", "status: two").unwrap();
        assert_eq!(told(&mut store, 1), ["[T1] dev-1: status: two"]);
    }

    #[test]
    fn a_telling_that_fails_moves_nothing() {
        let (_dir, _db, mut store) = board();
        store.post(ThreadId(1), "dev-1", "status: one").unwrap();
        let err = store
            .tell_lead(RepoId(1), |_| anyhow::bail!("stdout is gone"))
            .unwrap_err();
        assert_eq!(err.to_string(), "stdout is gone");
        assert_eq!(told(&mut store, 1), ["[T1] dev-1: status: one"]);
        let err = store.tell_lead(RepoId(99), |_| Ok(())).unwrap_err();
        assert!(err.to_string().contains("R99 has no lead"), "{err}");
    }

    #[test]
    fn a_teller_never_moves_the_cursor_back_over_another_tellers_post() {
        let (_dir, db, mut store) = board();
        store.post(ThreadId(1), "dev-1", "one").unwrap();
        let mut first = Vec::new();
        store
            .tell_lead(RepoId(1), |posts| {
                first = posts.iter().map(|p| line(p, false)).collect();
                // While this one writes, a post lands and the Stop hook tells both.
                let mut hook = Store::open(&db).unwrap();
                hook.post(ThreadId(1), "dev-1", "two").unwrap();
                assert_eq!(told(&mut hook, 1).len(), 2);
                Ok(())
            })
            .unwrap();
        assert_eq!(first, ["[T1] dev-1: one"]);
        assert!(told(&mut store, 1).is_empty(), "two was told again");
    }

    #[test]
    fn only_a_tower_lead_wait_or_an_old_stream_command_line_names_a_repo() {
        let tower = "/opt/homebrew/bin/tower";
        // A waiter that names no repo covers every repo its lead leads.
        assert_eq!(
            listener_argument(tower, "/opt/homebrew/bin/tower lead wait\n"),
            Some(None)
        );
        assert_eq!(listener_argument("tower", "tower lead wait"), Some(None));
        assert_eq!(listener_argument("tower", "tower lead stream"), None);
        fn ok<'a>(comm: &str, args: &'a str) -> Option<&'a str> {
            listener_argument(comm, args).flatten()
        }
        // A stream left running by an older tower, though the command is gone: a
        // listener the newest waiter must stop, never a lock it refuses.
        assert_eq!(
            ok(tower, "/opt/homebrew/bin/tower lead stream R1\n"),
            Some("R1")
        );
        assert_eq!(ok("tower", "tower lead stream M3"), Some("M3"));
        // A waiter holds the listener lock.
        assert_eq!(
            ok(tower, "/opt/homebrew/bin/tower lead wait R4\n"),
            Some("R4")
        );
        assert_eq!(ok("tower", "tower lead unread R1"), None);
        // A path with spaces, as a checkout under "Application Support" would have.
        let spaced = "/Users/x/My Tools/tower";
        assert_eq!(ok(spaced, &format!("{spaced} lead stream R2")), Some("R2"));
        // argv0 whose file name is not tower, though the path holds "tower".
        assert_eq!(
            ok(
                "/w/control-tower/towerd",
                "/w/control-tower/towerd lead stream R1"
            ),
            None
        );
        assert_eq!(ok("/w/tower/perl", "/w/tower/perl lead stream R1"), None);
        // Anything but exactly `lead wait`, `lead wait <repo>` or `lead stream <repo>`.
        for args in [
            "tower lead wait R1 R2",
            "tower lead stream",
            "tower lead stream R1 R2",
            "tower lead hook",
            "tower x lead stream R1",
            "tower watch",
        ] {
            assert_eq!(listener_argument("tower", args), None, "{args}");
        }
        // args that do not start with argv0 (ps cut it short, say).
        assert_eq!(ok(tower, "tower lead stream R1"), None);
    }

    #[test]
    fn listening_is_whether_a_waiter_holds_the_lock() {
        let (_dir, db, _store) = board();
        assert_eq!(
            lock_path(&db, RepoId(1)),
            db.with_file_name("board.db.R1.stream")
        );
        assert!(!listening(&db, RepoId(1)).unwrap());
        // Looking makes no lock file, so a look racing tower repo remove leaves none.
        assert!(!lock_path(&db, RepoId(1)).exists());
        // Looking does not hold it.
        assert!(!listening(&db, RepoId(1)).unwrap());
        let held = waiter_runs(&db, 1);
        assert!(listening(&db, RepoId(1)).unwrap());
        assert!(!listening(&db, RepoId(2)).unwrap(), "one lock per repo");
        assert!(!lock_path(&db, RepoId(2)).exists());
        drop(held);
        assert!(!listening(&db, RepoId(1)).unwrap());
    }

    /// A child process, killed and waited for when dropped, so a failing test leaves none.
    struct Kill(std::process::Child);

    impl Drop for Kill {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn a_waiter_lets_go_of_its_lock_even_while_a_child_shares_it() {
        // A child forked while the lock is held shares the lock file's open file, and with it
        // the lock, until it execs. This one shares it for its whole life, as its
        // stdin: letting go frees the lock at once all the same.
        let (_dir, db, _store) = board();
        let held = waiter_runs(&db, 1);
        let child = Kill(
            std::process::Command::new("sleep")
                .arg("30")
                .stdin(held.0.try_clone().unwrap())
                .spawn()
                .unwrap(),
        );
        assert!(listening(&db, RepoId(1)).unwrap());
        drop(held);
        assert!(!listening(&db, RepoId(1)).unwrap());
        drop(child);
    }

    #[test]
    fn a_look_lets_go_of_the_lock_it_took_even_while_a_child_shares_it() {
        // The same for a look, which takes the lock to see it free: a child sharing the
        // look's open file (as its stdin) does not keep the lock once the look is done.
        let (_dir, db, _store) = board();
        let path = lock_path(&db, RepoId(1));
        drop(open_lock(&path).unwrap());
        let file = File::open(&path).unwrap();
        let child = Kill(
            std::process::Command::new("sleep")
                .arg("30")
                .stdin(file.try_clone().unwrap())
                .spawn()
                .unwrap(),
        );
        assert!(!look(&file, &path).unwrap());
        drop(file);
        assert!(!listening(&db, RepoId(1)).unwrap());
        drop(child);
    }

    fn input(session: &str) -> String {
        serde_json::json!({
            "session_id": session,
            "hook_event_name": "Stop",
            "stop_hook_active": false,
        })
        .to_string()
    }

    #[test]
    fn the_hook_holds_only_an_attached_lead_and_once_per_batch() {
        let (_dir, db, mut store) = board();
        store.attach_lead(RepoId(1), "sess-1").unwrap();
        store.post(ThreadId(1), "dev-1", "status: one").unwrap();
        store
            .post(ThreadId(1), "dev-1", "@manager status: two")
            .unwrap();
        // Any other session passes: a worker, a lead that never attached, a stranger.
        assert_eq!(hook(&db, &input("sess-9")).unwrap(), None);
        let reply = hook(&db, &input("sess-1")).unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(v["decision"], "block");
        assert_eq!(
            v["reason"],
            "control-tower: 2 unread posts on the board of R1. Read a thread with tower thread \
             show T<n>, answer on the board, then end the turn.\n\
             [T1] dev-1: status: one\n\
             [T1] dev-1: @manager status: two\n\
             Your board waiter is not running: arm it with tower lead wait R1, run with Bash \
             run_in_background."
        );
        // Told: the next stop passes, and a stream would not repeat them.
        assert_eq!(hook(&db, &input("sess-1")).unwrap(), None);
        assert!(!store.has_unread(RepoId(1)).unwrap());
        // A progress post asks nothing of the lead: its stop passes, held for nothing.
        let task = store.add_task(MilestoneId(1), "Reviews").unwrap();
        let (doing, _) = store
            .open_thread(
                &BoardOf::Milestone(MilestoneId(1)),
                "cat-lead",
                Some(task),
                "Reviews",
                "you take it",
            )
            .unwrap();
        store.post_progress(doing, "dev-1", "step 2 of 3").unwrap();
        assert_eq!(hook(&db, &input("sess-1")).unwrap(), None);
        // With its stream running, the hook does not ask for one.
        let _held = waiter_runs(&db, 1);
        store.post(ThreadId(1), "dev-1", "status: three").unwrap();
        let reply = hook(&db, &input("sess-1")).unwrap().unwrap();
        assert!(!reply.contains("not running"), "{reply}");
        assert!(
            reply.contains("1 unread post on the board of R1"),
            "{reply}"
        );
    }

    /// Spec 3b: the Stop hook holds a turn for unread posts on any repo the lead leads.
    /// Before, it read the home repo only, so a post on a joined repo let the turn end.
    #[test]
    fn the_hook_holds_a_turn_for_unread_posts_only_on_a_joined_repo() {
        let (_dir, db, mut store) = joined_board();
        // Nothing unread on any board: the turn ends.
        assert_eq!(hook(&db, &input("sess-1")).unwrap(), None);
        // Nothing on the home board; one post in the piece on R3, one outside it on R2.
        let task = store.add_task(MilestoneId(4), "api").unwrap();
        let opened = store
            .open_thread(&m(4), "dev-9-api", Some(task), "API", "plan: read it")
            .unwrap();
        assert_eq!(opened, (ThreadId(4), RepoId(3)));
        store
            .open_thread(&m(3), "dev-7-rest", None, "Rest", "who leads this?")
            .unwrap();
        assert_eq!(store.unread_count(RepoId(1)).unwrap(), 0);
        let reply = hook(&db, &input("sess-1")).unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(v["decision"], "block");
        assert_eq!(
            v["reason"],
            "control-tower: 2 unread posts on the boards of R2 and R3. Read a thread with \
             tower thread show T<n>, answer on the board, then end the turn.\n\
             [R2 T5] dev-7-rest: who leads this? (outside your piece: pass it to the owner \
             once, do not work it)\n\
             [R3 T4 #1] dev-9-api: plan: read it\n\
             Your board waiter does not cover R1, R2 and R3: arm it with tower lead wait, with \
             no repo, run with Bash run_in_background."
        );
        // Told, on each board: the next stop passes.
        assert_eq!(hook(&db, &input("sess-1")).unwrap(), None);
        for repo in [1, 2, 3] {
            assert_eq!(store.unread_count(RepoId(repo)).unwrap(), 0, "R{repo}");
        }
        // With a waiter on two of its three repos, only the one with none is named.
        let two = [1, 2].map(|repo| waiter_runs(&db, repo));
        store.post(ThreadId(4), "dev-9-api", "ready").unwrap();
        let reply = hook(&db, &input("sess-1")).unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(
            v["reason"],
            "control-tower: 1 unread post on the board of R3. Read a thread with tower thread \
             show T<n>, answer on the board, then end the turn.\n\
             [R3 T4 #1] dev-9-api: ready\n\
             Your board waiter does not cover R3: arm it with tower lead wait, with no repo, \
             run with Bash run_in_background."
        );
        drop(two);
        // One board alone is named alone, and a waiter on every repo is not asked for.
        let _held = [1, 2, 3].map(|repo| waiter_runs(&db, repo));
        store.post(ThreadId(4), "dev-9-api", "done").unwrap();
        let reply = hook(&db, &input("sess-1")).unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(
            v["reason"],
            "control-tower: 1 unread post on the board of R3. Read a thread with tower thread \
             show T<n>, answer on the board, then end the turn.\n[R3 T4 #1] dev-9-api: done"
        );
    }

    /// #191 Stage 2: listening is per lead. A turn ends "with no waiter" unless one holds
    /// the lock of every repo the lead leads; a waiter on some of them does not make the
    /// lead listen, for the Stop hook or the StopFailure hook.
    #[test]
    fn a_turn_is_counted_unless_a_waiter_holds_every_repo_the_lead_leads() {
        let (_dir, db, mut store) = joined_board();
        assert_eq!(turns(&mut store, 1), 0);
        let home = waiter_runs(&db, 1);
        let second = waiter_runs(&db, 2);
        // R3 has none: counted. Before, the home repo's lock alone meant listening.
        ends_turn(&db, "sess-1");
        assert_eq!(turns(&mut store, 1), 1);
        turn_fails(&db, "sess-1", OVERLOADED);
        assert_eq!(turns(&mut store, 1), 2);
        let _third = waiter_runs(&db, 3);
        ends_turn(&db, "sess-1");
        turn_fails(&db, "sess-1", OVERLOADED);
        assert_eq!(turns(&mut store, 1), 2);
        // A joined repo's lock let go, or the home repo's: counted again.
        drop(second);
        ends_turn(&db, "sess-1");
        assert_eq!(turns(&mut store, 1), 3);
        let _second = waiter_runs(&db, 2);
        drop(home);
        ends_turn(&db, "sess-1");
        assert_eq!(turns(&mut store, 1), 4);
    }

    /// A writer that never takes a line: a reader that is gone.
    struct Gone;

    impl Write for Gone {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("stdout is gone"))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Spec 3b: `tower lead unread` with no repo covers every repo the lead leads, and a
    /// post or flag on a joined repo outside the piece is marked as such. Before, a lead
    /// read one repo a call, and nothing said which posts were not its to work.
    #[test]
    fn unread_with_no_repo_tells_every_board_and_marks_a_post_outside_the_piece() {
        let (_dir, db, mut store) = joined_board();
        let read = |store: &mut Store| {
            let mut out = Vec::new();
            unread_all(store, &db, RepoId(1), &mut out).unwrap();
            String::from_utf8(out).unwrap()
        };
        // Nothing unread and no waiter: nothing to say.
        assert_eq!(read(&mut store), "");
        store.post(ThreadId(1), "dev-1", "status: home").unwrap();
        let task = store.add_task(MilestoneId(2), "basket").unwrap();
        store
            .open_thread(
                &m(2),
                "dev-2-basket",
                Some(task),
                "Basket",
                "plan: the piece",
            )
            .unwrap();
        // Outside the piece: a thread about the whole joined repo, and another milestone's.
        store
            .post(ThreadId(2), "dev-7-rest", "who triages the rest?")
            .unwrap();
        store
            .open_thread(&m(3), "dev-7-rest", None, "Rest", "flag: stuck")
            .unwrap();
        store
            .open_thread(&m(4), "qa-9-api", None, "API", "tested")
            .unwrap();
        let mark = "outside your piece: pass it to the owner once, do not work it";
        let want = format!(
            "[R1 T1] dev-1: status: home\n\
             [R2 T4 #1] dev-2-basket: plan: the piece\n\
             [R2 T2] dev-7-rest: who triages the rest? ({mark})\n\
             [R2 T5] dev-7-rest: flag: stuck ({mark})\n\
             [R3 T6] qa-9-api: tested\n"
        );
        // A telling that fails moves no cursor, on any board.
        let err = unread_all(&mut store, &db, RepoId(1), &mut Gone).unwrap_err();
        assert!(format!("{err:#}").contains("stdout is gone"), "{err:#}");
        assert_eq!(read(&mut store), want);
        // Told once: each board's cursor moved.
        assert_eq!(read(&mut store), "");
        // One repo named still reads that board alone, with its board and the mark.
        store.post(ThreadId(1), "dev-1", "status: two").unwrap();
        store
            .post(ThreadId(5), "dev-7-rest", "still stuck")
            .unwrap();
        let mut out = Vec::new();
        unread(&mut store, &db, RepoId(2), &mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!("[R2 T5] dev-7-rest: still stuck ({mark})\n")
        );
        assert_eq!(store.unread_count(RepoId(1)).unwrap(), 1);
        assert_eq!(read(&mut store), "[R1 T1] dev-1: status: two\n");
        // Its waiter: on some of its repos it is said which have none; on all, that it runs.
        let _home = waiter_runs(&db, 1);
        assert_eq!(
            read(&mut store),
            "control-tower: no board waiter runs for R2 and R3: arm tower lead wait, with no \
             repo, which covers every repo you lead.\n"
        );
        let _joined = [2, 3].map(|repo| waiter_runs(&db, repo));
        assert_eq!(
            read(&mut store),
            "control-tower: your board waiter is already running for R1, R2 and R3, so do not \
             arm another.\n"
        );
    }

    /// The line a waiter ends on: a waiter of one repo names it in its commands, as it
    /// always has; a waiter of every repo names each board with posts and the commands with
    /// no repo.
    #[test]
    fn a_waiter_ends_on_a_line_naming_its_boards_and_how_to_read_them() {
        let (r1, r3) = (RepoId(1), RepoId(3));
        assert_eq!(
            Waited::Unread(vec![(r1, 1)]).line(Cover::Repo(r1)),
            "control-tower: 1 unread post on the board of R1: read it with tower lead unread \
             R1, then arm this waiter again."
        );
        assert_eq!(
            Waited::Unread(vec![(r1, 2), (r3, 1)]).line(Cover::Lead(r1)),
            "control-tower: 3 unread posts on the boards of R1 and R3: read them with tower \
             lead unread, then arm this waiter again."
        );
        assert_eq!(
            Waited::Unread(vec![(r3, 1)]).line(Cover::Lead(r1)),
            "control-tower: 1 unread post on the board of R3: read it with tower lead unread, \
             then arm this waiter again."
        );
        assert_eq!(
            Waited::NoLead.line(Cover::Repo(r3)),
            "control-tower: R3 has no lead any more (tower lead remove, or tower lead leave \
             for a repo it joined); this waiter ends, so do not arm it again."
        );
        assert_eq!(
            Waited::Stopped.line(Cover::Lead(r1)),
            "control-tower: this board waiter was stopped (a newer one took over a board it \
             covers, or it was asked to stop); tower lead unread says whether one runs."
        );
    }

    #[test]
    fn the_hook_refuses_input_it_cannot_read_and_makes_no_board() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("none.db");
        assert_eq!(hook(&db, &input("sess-1")).unwrap(), None);
        assert!(!db.exists(), "the hook made a board");
        let err = hook(&db, "not json").unwrap_err();
        assert!(
            format!("{err:#}").contains("not what Claude Code sends"),
            "{err:#}"
        );
    }

    /// The hook names `HOOK_NAMES` posts at most, and tells only those: the rest stay unread,
    /// so `tower lead unread` still lists them and the next stop holds for them. Before, the
    /// cursor moved past every unread post, named or not, and the ones past the cap were
    /// never shown to the lead.
    #[test]
    fn posts_past_the_hooks_cap_stay_unread() {
        let (_dir, db, mut store) = board();
        store.attach_lead(RepoId(1), "sess-1").unwrap();
        for n in 1..=HOOK_NAMES + 3 {
            store
                .post(ThreadId(1), "dev-1", &format!("post {n}"))
                .unwrap();
        }
        let _held = waiter_runs(&db, 1);
        let reply = hook(&db, &input("sess-1")).unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_str(&reply).unwrap();
        let text = v["reason"].as_str().unwrap();
        assert_eq!(text.lines().count(), 1 + HOOK_NAMES + 1, "{text}");
        assert!(
            text.starts_with("control-tower: 53 unread posts on the board of R1."),
            "{text}"
        );
        assert!(
            text.ends_with(
                "\n[T1] dev-1: post 50\nand 3 more, still unread: read them with tower lead \
                 unread R1."
            ),
            "{text}"
        );
        // The three it did not name are still unread, and read as any post is.
        assert_eq!(store.unread_count(RepoId(1)).unwrap(), 3);
        assert_eq!(
            told(&mut store, 1),
            [
                "[T1] dev-1: post 51",
                "[T1] dev-1: post 52",
                "[T1] dev-1: post 53"
            ]
        );
        assert_eq!(hook(&db, &input("sess-1")).unwrap(), None);
    }

    /// The cap is over every board a lead of several repos leads: the boards read first fill
    /// it, and what is left on any board stays unread there.
    #[test]
    fn the_hooks_cap_is_over_every_board_and_the_rest_stay_unread_on_theirs() {
        let (_dir, db, mut store) = joined_board();
        let task = store.add_task(MilestoneId(4), "api").unwrap();
        let (api, _) = store
            .open_thread(&m(4), "dev-9-api", Some(task), "API", "post 0")
            .unwrap();
        for n in 1..=30 {
            store
                .post(ThreadId(1), "dev-1", &format!("home {n}"))
                .unwrap();
            store.post(api, "dev-9-api", &format!("api {n}")).unwrap();
        }
        let _held = [1, 2, 3].map(|repo| waiter_runs(&db, repo));
        let reply = hook(&db, &input("sess-1")).unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_str(&reply).unwrap();
        let text = v["reason"].as_str().unwrap();
        // 30 on R1 and 31 on R3: all of R1's and the oldest 20 of R3's are named.
        assert!(
            text.starts_with(
                "control-tower: 61 unread posts on the boards of R1 and R3. Read a thread"
            ),
            "{text}"
        );
        assert_eq!(text.lines().count(), 1 + HOOK_NAMES + 1, "{text}");
        assert!(
            text.ends_with(
                "\n[R3 T4 #1] dev-9-api: api 19\nand 11 more, still unread: read them with \
                 tower lead unread."
            ),
            "{text}"
        );
        assert_eq!(store.unread_count(RepoId(1)).unwrap(), 0);
        assert_eq!(store.unread_count(RepoId(3)).unwrap(), 11);
        let mut out = Vec::new();
        unread_all(&mut store, &db, RepoId(1), &mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(
            out.starts_with("[R3 T4 #1] dev-9-api: api 20\n[R3 T4 #1] dev-9-api: api 21\n"),
            "{out}"
        );
        assert_eq!(out.lines().count(), 11 + 1, "{out}");
        assert_eq!(hook(&db, &input("sess-1")).unwrap(), None);
    }

    /// `claude agents --json` listing `sessions`, each (session id, status), shaped as
    /// Claude Code prints an interactive session. An invented example entry in that shape:
    ///
    /// {"id":"<id>","cwd":"/Users/me/src/<repo>","kind":"interactive","startedAt":1,
    /// "sessionId":"00000000-xxxx-xxxx-xxxx-xxxxxxxxxxxx","name":"<name>","pid":4242,
    /// "status":"idle"}
    fn agents(sessions: &[(&str, &str)]) -> String {
        let list: Vec<serde_json::Value> = (sessions.iter())
            .map(|(session, status)| {
                serde_json::json!({
                    "id": "a1", "cwd": "/somewhere", "kind": "interactive", "startedAt": 1,
                    "sessionId": session, "name": "cat-lead", "pid": 4242, "status": status,
                })
            })
            .collect();
        serde_json::Value::Array(list).to_string()
    }

    /// A look with `list` as `claude agents --json`, at `now`, with a fresh grace memory.
    fn look_with(store: &mut Store, db: &Path, list: &str, now: i64) -> Vec<String> {
        check_leads(store, db, || Ok(list.to_string()), now, &mut HashMap::new())
    }

    /// `session` ends a turn: its Stop hook runs, with nothing unread to hold it for.
    fn ends_turn(db: &Path, session: &str) {
        assert_eq!(hook(db, &input(session)).unwrap(), None);
    }

    /// How many turns the lead of `repo` has ended, by its Stop hook.
    fn turns(store: &mut Store, repo: i64) -> i64 {
        let leads = store.leads().unwrap();
        leads.iter().find(|l| l.repo == RepoId(repo)).unwrap().turns
    }

    /// The owner's awareness items still on the alert line, oldest first: "not listening"
    /// is never a question, so never need-you.
    fn items(store: &mut Store) -> Vec<String> {
        let board = store.load().unwrap();
        assert!(
            board.inbox.need_you.is_empty(),
            "{:?}",
            board.inbox.need_you
        );
        let mut texts: Vec<String> = (board.inbox.awareness.iter())
            .map(|a| a.message.text.clone())
            .collect();
        texts.reverse();
        texts
    }

    /// Holds `repo`'s listener lock as a running waiter would, until dropped, when it lets go
    /// as a waiter does (`Held`).
    fn waiter_runs(db: &Path, repo: i64) -> Held {
        let held = open_lock(&lock_path(db, RepoId(repo))).unwrap();
        held.try_lock().unwrap();
        Held(held)
    }

    /// `session` ends a turn on an API error that says `error`: its StopFailure hook runs.
    fn turn_fails(db: &Path, session: &str, error: &str) {
        let input = serde_json::json!({
            "session_id": session,
            "hook_event_name": "StopFailure",
            "error": "server_error",
            "last_assistant_message": format!("{error}\n"),
        });
        turn_failed(db, &input.to_string()).unwrap();
    }

    /// The text of the first message of thread `t` on `repo`'s board.
    fn opener(store: &mut Store, repo: i64, t: i64) -> String {
        let board = store.load().unwrap();
        let repo = (board.repos.iter()).find(|r| r.id == RepoId(repo)).unwrap();
        let thread = (repo.threads.iter())
            .find(|th| th.id == ThreadId(t))
            .unwrap();
        thread.messages[0].text.clone()
    }

    /// Thread `t` on `repo`'s board.
    fn thread_of(store: &mut Store, repo: i64, t: i64) -> crate::board::Thread {
        let board = store.load().unwrap();
        let repo = (board.repos.iter()).find(|r| r.id == RepoId(repo)).unwrap();
        (repo.threads.iter())
            .find(|th| th.id == ThreadId(t))
            .unwrap()
            .clone()
    }

    fn resolved(store: &mut Store, repo: i64, t: i64) -> bool {
        thread_of(store, repo, t).resolved.is_some()
    }

    /// The text of the last message of thread `t` on `repo`'s board.
    fn last_said(store: &mut Store, repo: i64, t: i64) -> String {
        let thread = thread_of(store, repo, t);
        thread.messages.last().unwrap().text.clone()
    }

    const OVERLOADED: &str = "The service is overloaded; try again shortly.";

    #[test]
    fn leads_one_error_stops_in_one_look_are_one_item_naming_each() {
        let (_dir, db, mut store) = board();
        store.attach_lead(RepoId(1), "sess-1").unwrap();
        store.attach_lead(RepoId(2), "sess-2").unwrap();
        let idle = agents(&[("sess-1", "idle"), ("sess-2", "idle")]);
        // Seen first idle with no waiter: the baseline. Then the provider fails both turns.
        assert!(look_with(&mut store, &db, &idle, 10).is_empty());
        turn_fails(&db, "sess-1", OVERLOADED);
        turn_fails(&db, "sess-2", OVERLOADED);
        // Each lead's own thread (T3, T4) opens; the owner is told once, in T5.
        assert_eq!(
            look_with(&mut store, &db, &idle, 30),
            [
                "Catalogue, the lead of R1, is not listening (its Claude session finished a turn \
                 without one); told the owner in T5",
                "Other, the lead of R2, is not listening (its Claude session finished a turn \
                 without one); told the owner in T5",
            ]
        );
        // Before, each opened its own item: two.
        assert_eq!(
            items(&mut store),
            [format!(
                "@manager one error stopped 2 leads, so none of them is listening: \
                 \"{OVERLOADED}\". Not listening: Catalogue, the lead of R1 (T3); Other, the lead \
                 of R2 (T4). Each one's thread says how to arm its waiter again; posts on its \
                 board wait until it next looks."
            )]
        );
        // Each thread is on the record, with no item of its own.
        assert!(
            opener(&mut store, 1, 3).starts_with(
                "Catalogue, the lead of R1, is not listening: no board waiter runs and its Claude \
                 session finished a turn without one, so posts on R1 wait"
            ),
            "{}",
            opener(&mut store, 1, 3)
        );
        assert!(opener(&mut store, 2, 4).starts_with("Other, the lead of R2, is not listening"));
        // Each ends on its own: R1 listening again resolves T3 alone, and is not raised again.
        let held = waiter_runs(&db, 1);
        assert_eq!(
            look_with(&mut store, &db, &idle, 40),
            ["Catalogue, the lead of R1, listens again; resolved T3"]
        );
        drop(held);
        let deaf: Vec<Option<ThreadId>> = store.leads().unwrap().iter().map(|l| l.deaf).collect();
        assert_eq!(deaf, [None, Some(ThreadId(4))]);
        assert!(look_with(&mut store, &db, &idle, 50).is_empty());
        // The owner's item stays while R2 is still not listening.
        assert_eq!(items(&mut store).len(), 1);
        assert!(!resolved(&mut store, 1, 5));
        // The last lead it names listens again: T4 and the item's T5 are resolved, with a
        // line saying so, and nothing is left on the alert line. Before, T5 stayed open.
        let held = waiter_runs(&db, 2);
        assert_eq!(
            look_with(&mut store, &db, &idle, 60),
            [
                "Other, the lead of R2, listens again; resolved T4, and T5, the owner's item it \
                 was the last open in"
            ]
        );
        drop(held);
        assert!(items(&mut store).is_empty());
        assert!(resolved(&mut store, 1, 5));
        assert_eq!(
            last_said(&mut store, 1, 5),
            "Every lead named here listens again or was taken off; the last: Other is \
             listening again: its board waiter for R2 runs."
        );
        // A new episode of either is its own again, and leaves T5 as it is.
        ends_turn(&db, "sess-1");
        assert_eq!(look_with(&mut store, &db, &idle, 70).len(), 1);
        assert_eq!(items(&mut store).len(), 1);
    }

    /// Spec 3b: the watch judges listening per lead, and a lead of several repos gets one
    /// item, on its home board, naming its repos. Listening means a waiter holds every
    /// repo's lock: with two of three held the lead is not listening, and only the third
    /// ends the episode. Before, the home repo's lock alone was listening.
    #[test]
    fn a_lead_of_three_repos_is_one_item_on_its_home_board_naming_them() {
        let (_dir, db, mut store) = joined_board();
        let idle = agents(&[("sess-1", "idle")]);
        assert!(look_with(&mut store, &db, &idle, 10).is_empty());
        ends_turn(&db, "sess-1");
        let _two = [1, 2].map(|repo| waiter_runs(&db, repo));
        assert_eq!(
            look_with(&mut store, &db, &idle, 30),
            [
                "Catalogue, the lead of R1, R2 and R3, is not listening (its Claude session \
                 finished a turn without one); told the owner in T4"
            ]
        );
        assert_eq!(
            items(&mut store),
            [
                "@manager Catalogue, the lead of R1, R2 and R3, is not listening: no board \
                 waiter runs for R3 and its Claude session finished a turn without one, so \
                 posts on R1, R2 and R3 wait until it next looks. If a session leads them, it \
                 arms one with tower lead wait, with no repo, run with Bash \
                 run_in_background, which covers every repo it leads; if nobody leads them \
                 any more, the lead is taken off with tower lead remove R1, once it has left \
                 each repo it joined (tower lead leave)."
            ]
        );
        // One thread, on its home board, and none on a board it joined.
        assert_eq!(
            thread_of(&mut store, 1, 4).title,
            crate::store::NOT_LISTENING
        );
        let board = store.load().unwrap();
        let threads: Vec<usize> = board.repos.iter().map(|r| r.threads.len()).collect();
        assert_eq!(threads, [2, 1, 1]);
        // Looked at again, with one more turn ended: still that one item.
        ends_turn(&db, "sess-1");
        assert!(look_with(&mut store, &db, &idle, 40).is_empty());
        assert_eq!(items(&mut store).len(), 1);
        // Its own item is never its unread post, on any board.
        for repo in [1, 2, 3] {
            assert_eq!(store.unread_count(RepoId(repo)).unwrap(), 0, "R{repo}");
        }
        // The third lock held: it listens again.
        let _third = waiter_runs(&db, 3);
        assert_eq!(
            look_with(&mut store, &db, &idle, 50),
            ["Catalogue, the lead of R1, R2 and R3, listens again; resolved T4"]
        );
        assert_eq!(
            last_said(&mut store, 1, 4),
            "Catalogue is listening again: its board waiter for R1, R2 and R3 runs."
        );
        assert!(items(&mut store).is_empty());
    }

    /// Spec 3b: a join or a leave updates the lead's one not-listening item rather than
    /// raising another: one plain line in the episode's thread, with no mention, so it is no
    /// item of its own, saying which repos the lead leads now.
    #[test]
    fn a_join_or_a_leave_while_not_listening_updates_the_one_item() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("board.db");
        let mut store = Store::open(&db).unwrap();
        store.exec_sql("INSERT INTO repo (path) VALUES (NULL), (NULL)");
        for (title, repo) in [("MVP", 1), ("Piece", 2)] {
            store.add_milestone(title, "g", Some(RepoId(repo))).unwrap();
        }
        store
            .add_lead(RepoOf::Repo(RepoId(1)), "Catalogue", "cat-lead", None)
            .unwrap();
        store.attach_lead(RepoId(1), "sess-1").unwrap();
        let idle = agents(&[("sess-1", "idle")]);
        assert!(look_with(&mut store, &db, &idle, 10).is_empty());
        ends_turn(&db, "sess-1");
        assert_eq!(look_with(&mut store, &db, &idle, 30).len(), 1);
        let not_listening = |store: &mut Store| -> usize {
            (items(store).iter())
                .filter(|text| text.contains("not listening"))
                .count()
        };
        assert_eq!(not_listening(&mut store), 1);
        assert_eq!(thread_of(&mut store, 1, 1).messages.len(), 1);

        store
            .join_lead(Some("sess-1"), RepoId(2), &[MilestoneId(2)], Some("go"))
            .unwrap();
        assert_eq!(
            last_said(&mut store, 1, 1),
            "Catalogue joined R2: it now leads R1 and R2."
        );
        // No second item, no second thread, and the look raises nothing more.
        assert_eq!(not_listening(&mut store), 1);
        assert_eq!(items(&mut store).len(), 1);
        assert!(look_with(&mut store, &db, &idle, 40).is_empty());
        assert_eq!(thread_of(&mut store, 1, 1).messages.len(), 2);

        // Its piece done, it leaves: the same thread is told, and the leave's own post to
        // the owner, on the board it left, is the leave's item, not a second episode.
        let task = store.add_task(MilestoneId(2), "basket").unwrap();
        store.set_task_stage(task, Stage::Done).unwrap();
        store.mark_milestone_done(MilestoneId(2)).unwrap();
        store.leave_lead(Some("sess-1"), RepoId(2)).unwrap();
        assert_eq!(
            last_said(&mut store, 1, 1),
            "Catalogue left R2: it now leads R1."
        );
        assert_eq!(thread_of(&mut store, 1, 1).messages.len(), 3);
        assert!(look_with(&mut store, &db, &idle, 50).is_empty());
        let deaf: Vec<Option<ThreadId>> = store.leads().unwrap().iter().map(|l| l.deaf).collect();
        assert_eq!(deaf, [Some(ThreadId(1))]);
        // A lead that listens gets no such line: nothing is open to update.
        let _held = waiter_runs(&db, 1);
        assert_eq!(look_with(&mut store, &db, &idle, 60).len(), 1);
        store
            .join_lead(Some("sess-1"), RepoId(2), &[MilestoneId(2)], Some("again"))
            .unwrap();
        assert_eq!(thread_of(&mut store, 1, 1).messages.len(), 4);
        assert!(resolved(&mut store, 1, 1));
    }

    /// #146 with spec 3b: leads one API error stopped are still one item for the owner, and
    /// a lead of several repos is named there once, with its repos.
    #[test]
    fn one_error_stopping_a_lead_of_three_repos_and_another_is_one_item() {
        let (_dir, db, mut store) = joined_board();
        store.exec_sql("INSERT INTO repo (path) VALUES (NULL)");
        store.add_milestone("Shop", "g", Some(RepoId(4))).unwrap();
        store
            .add_lead(RepoOf::Repo(RepoId(4)), "Other", "other-lead", None)
            .unwrap();
        store.attach_lead(RepoId(4), "sess-2").unwrap();
        let idle = agents(&[("sess-1", "idle"), ("sess-2", "idle")]);
        assert!(look_with(&mut store, &db, &idle, 10).is_empty());
        turn_fails(&db, "sess-1", OVERLOADED);
        turn_fails(&db, "sess-2", OVERLOADED);
        assert_eq!(
            look_with(&mut store, &db, &idle, 30),
            [
                "Catalogue, the lead of R1, R2 and R3, is not listening (its Claude session \
                 finished a turn without one); told the owner in T6",
                "Other, the lead of R4, is not listening (its Claude session finished a turn \
                 without one); told the owner in T6",
            ]
        );
        assert_eq!(
            items(&mut store),
            [format!(
                "@manager one error stopped 2 leads, so none of them is listening: \
                 \"{OVERLOADED}\". Not listening: Catalogue, the lead of R1, R2 and R3 (T4); \
                 Other, the lead of R4 (T5). Each one's thread says how to arm its waiter \
                 again; posts on its board wait until it next looks."
            )]
        );
    }

    #[test]
    fn the_last_lead_of_a_shared_item_taken_off_resolves_it() {
        let (_dir, db, mut store) = board();
        store.attach_lead(RepoId(1), "sess-1").unwrap();
        store.attach_lead(RepoId(2), "sess-2").unwrap();
        let idle = agents(&[("sess-1", "idle"), ("sess-2", "idle")]);
        assert!(look_with(&mut store, &db, &idle, 10).is_empty());
        turn_fails(&db, "sess-1", OVERLOADED);
        turn_fails(&db, "sess-2", OVERLOADED);
        assert_eq!(look_with(&mut store, &db, &idle, 30).len(), 2);
        // R1, the lead whose board holds the item, is taken off first: the item stays for R2.
        store
            .remove_lead(RepoId(1), "nobody leads R1 any more")
            .unwrap();
        assert!(!resolved(&mut store, 1, 5));
        assert_eq!(items(&mut store).len(), 1);
        store
            .remove_lead(RepoId(2), "nobody leads R2 any more")
            .unwrap();
        assert!(resolved(&mut store, 1, 5));
        assert_eq!(
            last_said(&mut store, 1, 5),
            "Every lead named here listens again or was taken off; the last: nobody leads R2 \
             any more"
        );
        assert!(items(&mut store).is_empty());
    }

    #[test]
    fn a_lead_whose_shared_item_goes_with_a_removed_repo_is_its_own_item_again() {
        // R1 goes with its lead, or after its lead was taken off.
        for lead_first in [false, true] {
            let (_dir, db, mut store) = board();
            store.attach_lead(RepoId(1), "sess-1").unwrap();
            store.attach_lead(RepoId(2), "sess-2").unwrap();
            let idle = agents(&[("sess-1", "idle"), ("sess-2", "idle")]);
            assert!(look_with(&mut store, &db, &idle, 10).is_empty());
            turn_fails(&db, "sess-1", OVERLOADED);
            turn_fails(&db, "sess-2", OVERLOADED);
            // T3 (R1) and T4 (R2) are the leads' own threads, T5 on R1's board the item.
            assert_eq!(look_with(&mut store, &db, &idle, 30).len(), 2);
            if lead_first {
                store
                    .remove_lead(RepoId(1), "nobody leads R1 any more")
                    .unwrap();
            }
            // R1 must hold no milestone to go: M1 moves to R2.
            let to_r2 = crate::store::MilestoneFields {
                repo: Some(RepoId(2)),
                ..Default::default()
            };
            store.set_milestone(MilestoneId(1), to_r2).unwrap();
            store.remove_repo(RepoId(1)).unwrap();
            // T5 went with R1. R2 is still not listening: its own thread is its item now.
            // Before, R2 was left with no item at all.
            assert_eq!(
                items(&mut store),
                [
                    "@manager Other, the lead of R2, is still not listening; the item that named \
                  it went with R1."
                ],
                "lead first: {lead_first}"
            );
            // Once it listens again, its thread resolves and nothing is left.
            let held = waiter_runs(&db, 2);
            assert_eq!(
                look_with(&mut store, &db, &idle, 40),
                ["Other, the lead of R2, listens again; resolved T4"]
            );
            drop(held);
            assert!(items(&mut store).is_empty(), "lead first: {lead_first}");
        }
    }

    #[test]
    fn leads_stopped_by_different_errors_or_none_are_an_item_each() {
        for second in [Some("Rate limited until 10:00."), None] {
            let (_dir, db, mut store) = board();
            store.attach_lead(RepoId(1), "sess-1").unwrap();
            store.attach_lead(RepoId(2), "sess-2").unwrap();
            let idle = agents(&[("sess-1", "idle"), ("sess-2", "idle")]);
            assert!(look_with(&mut store, &db, &idle, 10).is_empty());
            turn_fails(&db, "sess-1", OVERLOADED);
            match second {
                Some(error) => turn_fails(&db, "sess-2", error),
                // A turn that ended well: its Stop records no error.
                None => {
                    turn_fails(&db, "sess-2", OVERLOADED);
                    ends_turn(&db, "sess-2");
                }
            }
            // Grouping every failed turn, whatever its error, or keeping the error of an
            // earlier turn, would make these one item.
            assert_eq!(look_with(&mut store, &db, &idle, 30).len(), 2);
            let items = items(&mut store);
            assert_eq!(items.len(), 2, "{second:?}: {items:?}");
            assert!(items[0].starts_with("@manager Catalogue, the lead of R1, is not listening"));
            assert!(items[1].starts_with("@manager Other, the lead of R2, is not listening"));
        }
    }

    #[test]
    fn the_hook_counts_a_turn_the_attached_session_ends_with_no_waiter_only() {
        let (_dir, db, mut store) = board();
        store.attach_lead(RepoId(1), "sess-1").unwrap();
        ends_turn(&db, "sess-1");
        ends_turn(&db, "sess-1");
        // A worker, a stranger, the other lead's never-attached session: not counted.
        for other in ["sess-9", "other-lead"] {
            ends_turn(&db, other);
        }
        assert_eq!((turns(&mut store, 1), turns(&mut store, 2)), (2, 0));
        // A stop held for unread posts goes on: no turn ended, not counted; the stop that
        // then ends it is.
        store.post(ThreadId(1), "dev-1", "status: one").unwrap();
        assert!(hook(&db, &input("sess-1")).unwrap().is_some());
        assert_eq!(turns(&mut store, 1), 2);
        ends_turn(&db, "sess-1");
        assert_eq!(turns(&mut store, 1), 3);
        // A turn ended with its waiter running is no turn without one: not counted.
        let held = waiter_runs(&db, 1);
        ends_turn(&db, "sess-1");
        assert_eq!(turns(&mut store, 1), 3);
        drop(held);
        // Re-attached to a new session: the old one's stops no longer count.
        store.attach_lead(RepoId(1), "sess-2").unwrap();
        ends_turn(&db, "sess-1");
        assert_eq!(turns(&mut store, 1), 3);
        ends_turn(&db, "sess-2");
        assert_eq!(turns(&mut store, 1), 4);
    }

    #[test]
    fn a_short_turn_right_after_a_look_that_saw_the_waiter_is_counted() {
        let (_dir, db, mut store) = board();
        store.attach_lead(RepoId(1), "sess-1").unwrap();
        let idle = agents(&[("sess-1", "idle")]);
        // A look sees its waiter running. Before the next, the waiter ends on a post, and
        // the lead reads it and ends a short turn without re-arming, then sits idle: the
        // next look raises it.
        let held = waiter_runs(&db, 1);
        assert!(look_with(&mut store, &db, &idle, 10).is_empty());
        drop(held);
        ends_turn(&db, "sess-1");
        assert_eq!(
            look_with(&mut store, &db, &idle, 30),
            [
                "Catalogue, the lead of R1, is not listening (its Claude session finished a turn \
                 without one); told the owner in T3"
            ]
        );
        // Resolved by its waiter, then the same again: raised again, as a new episode.
        let held = waiter_runs(&db, 1);
        assert_eq!(look_with(&mut store, &db, &idle, 40).len(), 1);
        drop(held);
        ends_turn(&db, "sess-1");
        assert_eq!(look_with(&mut store, &db, &idle, 50).len(), 1);
        // Re-armed in that turn instead: the turn is not counted, nothing raised.
        let held = waiter_runs(&db, 1);
        assert_eq!(look_with(&mut store, &db, &idle, 60).len(), 1);
        drop(held);
        let held = waiter_runs(&db, 1);
        ends_turn(&db, "sess-1");
        drop(held);
        assert!(look_with(&mut store, &db, &idle, 70).is_empty());
        assert_eq!(items(&mut store).len(), 0);
    }

    #[test]
    fn the_gap_between_a_waiters_end_and_its_re_arm_never_raises() {
        let (_dir, db, mut store) = board();
        // R2's lead never attached: never checked by its session.
        store.attach_lead(RepoId(1), "sess-1").unwrap();
        let other = ("sess-x", "idle");
        let look = |store: &mut Store, status: &str| {
            look_with(store, &db, &agents(&[("sess-1", status), other]), 10)
        };
        // An empty list says nothing.
        assert!(look_with(&mut store, &db, &agents(&[]), 10).is_empty());
        // With its waiter running, claude is not even asked, and nothing is recorded.
        let held = waiter_runs(&db, 1);
        let never = || -> Result<String> { panic!("claude was asked") };
        assert!(check_leads(&mut store, &db, never, 10, &mut HashMap::new()).is_empty());
        drop(held);
        // The waiter ended on a post while the lead was idle: no listener, idle, seen first
        // before its end notice has started a turn.
        assert!(look(&mut store, "idle").is_empty());
        assert!(
            look(&mut store, "idle").is_empty(),
            "idle since: still the gap"
        );
        // The end notice wakes it; it reads, re-arms in that turn and ends it.
        assert!(look(&mut store, "busy").is_empty());
        let held = waiter_runs(&db, 1);
        ends_turn(&db, "sess-1");
        assert!(look(&mut store, "idle").is_empty());
        drop(held);
        // The next end: seen first again now, not compared with the last episode's count.
        assert!(look(&mut store, "idle").is_empty());
        assert!(look(&mut store, "idle").is_empty());
        assert!(items(&mut store).is_empty());
        // It finished a turn and did not re-arm: now it is not listening.
        assert!(look(&mut store, "busy").is_empty());
        ends_turn(&db, "sess-1");
        assert_eq!(
            look(&mut store, "idle"),
            [
                "Catalogue, the lead of R1, is not listening (its Claude session finished a turn \
                 without one); told the owner in T3"
            ]
        );
        assert_eq!(
            items(&mut store),
            [
                "@manager Catalogue, the lead of R1, is not listening: no board waiter runs and \
                 its Claude session finished a turn without one, so posts on R1 wait until it \
                 next looks. If a session leads R1, it arms one with tower lead wait R1, run \
                 with Bash run_in_background; if nobody leads R1 any more, take the lead off \
                 with tower lead remove R1."
            ]
        );
        let thread = store.thread(ThreadId(3)).unwrap();
        assert_eq!(
            (thread.title.as_str(), thread.task),
            (crate::store::NOT_LISTENING, None)
        );
        // Once per episode, another turn or gone alike.
        ends_turn(&db, "sess-1");
        assert!(look(&mut store, "idle").is_empty());
        assert!(look_with(&mut store, &db, &agents(&[other]), 30).is_empty());
        assert_eq!(items(&mut store).len(), 1);
        // A waiter runs: the episode ends, its thread resolved by system, off the alert line.
        let held = waiter_runs(&db, 1);
        assert_eq!(
            look(&mut store, "idle"),
            ["Catalogue, the lead of R1, listens again; resolved T3"]
        );
        let thread = store.thread(ThreadId(3)).unwrap();
        assert_eq!(
            thread.resolved.as_ref().map(|r| r.by.as_str()),
            Some("system")
        );
        assert!(items(&mut store).is_empty());
        assert!(look(&mut store, "idle").is_empty());
        // Its session gone from Claude's list and no waiter: at once a new episode, a new item.
        drop(held);
        assert_eq!(
            look_with(&mut store, &db, &agents(&[other]), 60),
            [
                "Catalogue, the lead of R1, is not listening (its Claude session is gone); told \
                 the owner in T4"
            ]
        );
    }

    #[test]
    fn a_turn_seen_busy_with_no_waiter_and_then_idle_is_not_listening() {
        let (_dir, db, mut store) = board();
        store.attach_lead(RepoId(1), "sess-1").unwrap();
        let look = |store: &mut Store, status: &str| {
            look_with(store, &db, &agents(&[("sess-1", status)]), 10)
        };
        // The waiter ended while the lead worked; it went on working and ended the turn
        // without re-arming, then sat idle: raised at its first idle look.
        assert!(look(&mut store, "busy").is_empty());
        assert!(look(&mut store, "busy").is_empty());
        ends_turn(&db, "sess-1");
        assert_eq!(
            look(&mut store, "idle"),
            [
                "Catalogue, the lead of R1, is not listening (its Claude session finished a turn \
                 without one); told the owner in T3"
            ]
        );
        assert!(look(&mut store, "idle").is_empty(), "raised twice");
        // A status that is neither busy nor idle (or none) says nothing about a turn: not
        // recorded, so a turn ended after it does not raise at the first idle look.
        let (_dir, db, mut store) = board();
        store.attach_lead(RepoId(1), "sess-1").unwrap();
        let look = |store: &mut Store, list: &str| look_with(store, &db, list, 10);
        let unknown = agents(&[("sess-1", "waiting")]);
        let bare = r#"[{"sessionId":"sess-1","kind":"background","state":"blocked"}]"#;
        for list in [unknown.as_str(), bare] {
            assert!(look(&mut store, list).is_empty());
        }
        ends_turn(&db, "sess-1");
        assert!(look(&mut store, &agents(&[("sess-1", "idle")])).is_empty());
        // Busy and re-armed before the turn ended: that turn is not counted, nothing raised.
        let busy = agents(&[("sess-1", "busy")]);
        assert!(look(&mut store, &busy).is_empty());
        let held = waiter_runs(&db, 1);
        assert!(look(&mut store, &busy).is_empty());
        ends_turn(&db, "sess-1");
        drop(held);
        let idle = agents(&[("sess-1", "idle")]);
        assert!(look(&mut store, &idle).is_empty());
        assert!(look(&mut store, &idle).is_empty());
        assert!(items(&mut store).is_empty());
    }

    #[test]
    fn a_status_that_is_not_a_string_is_unknown_not_a_failed_read() {
        let (_dir, db, mut store) = board();
        store.attach_lead(RepoId(1), "sess-1").unwrap();
        // Read as the core reads the list: nothing to judge by, so no line, no item and no
        // quiet turn recorded, as for a status this build does not know.
        for status in ["5", "null", r#"{"busy":true}"#] {
            let list = format!(r#"[{{"sessionId":"sess-1","name":"cat-lead","status":{status}}}]"#);
            assert!(look_with(&mut store, &db, &list, 10).is_empty(), "{list}");
        }
        ends_turn(&db, "sess-1");
        assert!(look_with(&mut store, &db, &agents(&[("sess-1", "idle")]), 20).is_empty());
        assert!(items(&mut store).is_empty());
    }

    /// `list` (a `claude agents --json` list, whose entries give a name, pid and sessionId of
    /// the types Claude lists) with another session after it whose name, pid and sessionId
    /// are not: one odd entry beside good ones.
    fn with_odd_entry(list: &str) -> String {
        let mut list: Vec<serde_json::Value> = serde_json::from_str(list).unwrap();
        list.push(serde_json::json!({
            "sessionId": 9, "name": 5, "pid": "301", "kind": "interactive", "status": "busy",
        }));
        serde_json::Value::Array(list).to_string()
    }

    #[test]
    fn an_odd_entry_for_another_session_never_stops_the_lead_being_judged() {
        let (_dir, db, mut store) = board();
        store.attach_lead(RepoId(1), "sess-1").unwrap();
        let idle = with_odd_entry(&agents(&[("sess-1", "idle")]));
        assert!(look_with(&mut store, &db, &idle, 10).is_empty());
        ends_turn(&db, "sess-1");
        let log = look_with(&mut store, &db, &idle, 20);
        assert_eq!(log.len(), 1, "{log:?}");
        assert!(
            log[0].starts_with(
                "Catalogue, the lead of R1, is not listening (its Claude session finished a turn \
                 without one)"
            ),
            "{log:?}"
        );
    }

    #[test]
    fn a_list_that_names_no_session_id_says_nothing_about_a_lead() {
        let (_dir, db, mut store) = board();
        store.attach_lead(RepoId(1), "sess-1").unwrap();
        assert!(look_with(&mut store, &db, &agents(&[("sess-1", "idle")]), 10).is_empty());
        ends_turn(&db, "sess-1");
        // No entry gives a session id (none, or null): not the lead's session gone.
        let none = r#"[{"name":"cat-lead","status":"idle"},{"sessionId":null,"status":"busy"}]"#;
        assert!(look_with(&mut store, &db, none, 20).is_empty());
        // Every session id of another type: Claude's format changed, a list that cannot be
        // read, said once, never the lead's session gone.
        let odd = r#"[{"sessionId":9,"name":"cat-lead","status":"idle"}]"#;
        assert_eq!(
            look_with(&mut store, &db, odd, 20),
            [
                "could not check the leads are listening: claude agents --json said something \
                 unexpected: no session's sessionId is a string"
            ]
        );
        assert!(items(&mut store).is_empty());
    }

    #[test]
    fn an_odd_entry_for_another_session_never_stops_a_lead_attaching() {
        let (_dir, db, mut store) = board();
        let lead = r#"[{"sessionId":"sess-2","name":"cat-lead","pid":4242,"kind":"interactive"}]"#;
        let lists = with_odd_entry(lead);
        let reply = session_start(
            &db,
            &start("sess-2", "startup", Some("cat-lead")),
            None,
            None,
            || Ok(lists.clone()),
        );
        assert!(context(reply.unwrap()).is_some());
        assert_eq!(attached(&mut store, 1).as_deref(), Some("sess-2"));
        // The lead's live workers, on a compact, still read from the same list.
        let reply = session_start(
            &db,
            &start("sess-2", "compact", Some("cat-lead")),
            None,
            None,
            || Ok(lists.clone()),
        );
        assert!(context(reply.unwrap()).is_some());
    }

    #[test]
    fn a_short_turn_between_two_looks_is_counted() {
        let (_dir, db, mut store) = board();
        store.attach_lead(RepoId(1), "sess-1").unwrap();
        let idle = agents(&[("sess-1", "idle")]);
        // Seen idle with no waiter; a whole turn starts and ends before the next look, which
        // sees it idle again: the hook counted the turn, so it is not listening.
        assert!(look_with(&mut store, &db, &idle, 10).is_empty());
        ends_turn(&db, "sess-1");
        assert_eq!(look_with(&mut store, &db, &idle, 30).len(), 1);
    }

    #[test]
    fn a_new_session_starts_the_look_afresh() {
        let (_dir, db, mut store) = board();
        store.attach_lead(RepoId(1), "sess-1").unwrap();
        let look = |store: &mut Store, session: &str| {
            look_with(store, &db, &agents(&[(session, "idle")]), 10)
        };
        assert!(look(&mut store, "sess-1").is_empty());
        // The lead restarted and attached again: what the watch saw of sess-1 goes.
        ends_turn(&db, "sess-1");
        store.attach_lead(RepoId(1), "sess-2").unwrap();
        assert!(look(&mut store, "sess-2").is_empty());
        assert!(look(&mut store, "sess-2").is_empty());
        ends_turn(&db, "sess-2");
        assert_eq!(look(&mut store, "sess-2").len(), 1);
    }

    #[test]
    fn an_episode_its_thread_resolved_by_hand_ends_quietly_when_a_waiter_runs() {
        let (_dir, db, mut store) = board();
        store.attach_lead(RepoId(1), "sess-1").unwrap();
        let idle = agents(&[("sess-1", "idle")]);
        let look = |store: &mut Store| {
            ends_turn(&db, "sess-1");
            look_with(store, &db, &idle, 10)
        };
        assert!(look(&mut store).is_empty());
        assert_eq!(look(&mut store).len(), 1);
        store
            .resolve_thread(ThreadId(3), "cat-lead", "re-armed")
            .unwrap();
        // Still deaf: no second item while the episode is open.
        assert!(look(&mut store).is_empty());
        let _held = waiter_runs(&db, 1);
        assert_eq!(
            look(&mut store),
            ["Catalogue, the lead of R1, listens again; resolved T3"]
        );
        let thread = store.thread(ThreadId(3)).unwrap();
        assert_eq!(thread.messages.last().unwrap().text, "re-armed");
    }

    #[test]
    fn the_watchs_own_not_listening_posts_are_never_the_leads_unread() {
        let (_dir, db, mut store) = board();
        store.attach_lead(RepoId(1), "sess-1").unwrap();
        let gone = agents(&[("sess-x", "idle")]);
        assert_eq!(look_with(&mut store, &db, &gone, 10).len(), 1);
        // The owner answering there is for the lead; the watch's own posts are not.
        store.post(ThreadId(3), "manager", "please re-arm").unwrap();
        let _held = waiter_runs(&db, 1);
        assert_eq!(look_with(&mut store, &db, &gone, 20).len(), 1);
        assert_eq!(told(&mut store, 1), ["[T3] manager: please re-arm"]);
        // A system post anywhere else (a flag in a task's thread) still is.
        store.exec_sql(
            "INSERT INTO message (thread_id, author, text, posted_at) VALUES (1, 'system', 'flag', 30)",
        );
        assert_eq!(told(&mut store, 1), ["[T1] system: flag"]);
    }

    #[test]
    fn a_claude_list_failing_or_garbled_is_one_logged_line_and_changes_nothing() {
        let (_dir, db, mut store) = board();
        // Both leads attached, neither listening, the lead of R1 seen idle once.
        store.attach_lead(RepoId(1), "sess-1").unwrap();
        store.attach_lead(RepoId(2), "sess-2").unwrap();
        let idle = agents(&[("sess-1", "idle"), ("sess-2", "busy")]);
        assert!(look_with(&mut store, &db, &idle, 10).is_empty());
        ends_turn(&db, "sess-1");
        let before = store.leads().unwrap();
        // Garbled, or claude failing: asked once for both leads, one line, nothing raised.
        let asked = std::cell::Cell::new(0);
        let garbled = || {
            asked.set(asked.get() + 1);
            Ok("nonsense".to_string())
        };
        let log = check_leads(&mut store, &db, garbled, 20, &mut HashMap::new());
        assert_eq!(asked.get(), 1);
        assert_eq!(log.len(), 1, "{log:?}");
        assert!(
            log[0].starts_with(
                "could not check the leads are listening: claude agents --json said something \
                 unexpected"
            ),
            "{log:?}"
        );
        let failing = || -> Result<String> { anyhow::bail!("claude agents --json exited 1: no") };
        assert_eq!(
            check_leads(&mut store, &db, failing, 20, &mut HashMap::new()),
            ["could not check the leads are listening: claude agents --json exited 1: no"]
        );
        assert_eq!(store.leads().unwrap(), before);
        assert!(items(&mut store).is_empty());
        // Read again, the turn it ended is still there to raise.
        assert_eq!(look_with(&mut store, &db, &idle, 30).len(), 1);
    }

    fn start(session: &str, source: &str, title: Option<&str>) -> String {
        let mut v = serde_json::json!({
            "session_id": session,
            "hook_event_name": "SessionStart",
            "source": source,
            "cwd": "/somewhere",
        });
        if let Some(t) = title {
            v["session_title"] = t.into();
        }
        v.to_string()
    }

    /// `claude agents --json` listing `sessions`, each (id, name).
    fn claude_lists(sessions: &[(&str, &str)]) -> String {
        let list: Vec<serde_json::Value> = (sessions.iter())
            .map(|(id, name)| {
                serde_json::json!({"sessionId": id, "name": name, "kind": "interactive"})
            })
            .collect();
        serde_json::Value::Array(list).to_string()
    }

    /// The context a SessionStart reply adds, or `None` for no reply.
    fn context(reply: Option<String>) -> Option<String> {
        reply.map(|r| {
            let v: serde_json::Value = serde_json::from_str(&r).unwrap();
            assert_eq!(v["hookSpecificOutput"]["hookEventName"], "SessionStart");
            v["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .unwrap()
                .to_string()
        })
    }

    fn attached(store: &mut Store, repo: i64) -> Option<String> {
        (store.attached_leads().unwrap().into_iter())
            .find(|a| a.repo == RepoId(repo))
            .and_then(|a| a.claude_session)
    }

    #[test]
    fn a_session_named_as_no_lead_passes_without_asking_claude_or_writing() {
        let (dir, db, mut store) = board();
        store.attach_lead(RepoId(1), "sess-1").unwrap();
        let never = || -> Result<String> { panic!("claude was asked") };
        // No name, a blank one, a name no lead has, and a lead's display name (not its
        // session): all pass at once.
        for title in [None, Some("  "), Some("dev-4"), Some("Catalogue")] {
            let reply =
                session_start(&db, &start("sess-9", "startup", title), None, None, never).unwrap();
            assert_eq!(reply, None, "{title:?}");
        }
        assert_eq!(attached(&mut store, 1).as_deref(), Some("sess-1"));
        // A board that does not exist is not made.
        let none = dir.path().join("none.db");
        let reply = session_start(
            &none,
            &start("s", "startup", Some("cat-lead")),
            None,
            None,
            never,
        );
        assert_eq!(reply.unwrap(), None);
        assert!(!none.exists());
        // Input that is not a SessionStart's is an error for the caller to keep quiet.
        assert!(session_start(&db, "{}", None, None, never).is_err());
    }

    /// #184: a lead on the board from before the rule, under a session a post cannot mention
    /// whole, is told how to rename each time it attaches, after how to resume and before
    /// the terminal's notice. The lead of R1, whose names can be mentioned, is told nothing
    /// more (`a_restarted_lead_is_attached_and_told_how_to_resume_by_source`).
    #[test]
    fn a_lead_a_post_cannot_mention_is_told_how_to_rename_when_it_attaches() {
        let (_dir, db, mut store) = board();
        store.exec_sql(
            "UPDATE lead SET name = 'Other Lead', session = 'Other Lead' WHERE home_repo = 2",
        );
        let rename = "control-tower: your session name, \"Other Lead\", cannot be mentioned \
                      whole in a post, so no one can address you by it. Rename: ask the owner \
                      to run /rename other-lead in this session, then run tower lead set R2 \
                      --name other-lead --session other-lead and tower lead attach R2";
        for (n, source) in [(1, "startup"), (2, "resume"), (3, "compact")] {
            let id = format!("sess-{n}");
            let lists = claude_lists(&[(&id, "Other Lead")]);
            let reply = session_start(
                &db,
                &start(&id, source, Some("Other Lead")),
                Some("outside notice"),
                None,
                || Ok(lists.clone()),
            );
            let text = context(reply.unwrap()).unwrap();
            assert!(
                text.ends_with(&format!("\n{rename}\noutside notice")),
                "{source}: {text}"
            );
            assert_eq!(text.matches("Rename:").count(), 1, "{source}: {text}");
            assert_eq!(attached(&mut store, 2), Some(id), "{source}");
        }
        // Only its display name: the session is the name to take.
        store.exec_sql("UPDATE lead SET session = 'other-lead' WHERE home_repo = 2");
        let lists = claude_lists(&[("sess-4", "other-lead")]);
        let reply = session_start(
            &db,
            &start("sess-4", "startup", Some("other-lead")),
            None,
            None,
            || Ok(lists.clone()),
        );
        let text = context(reply.unwrap()).unwrap();
        assert!(
            text.ends_with(
                "\ncontrol-tower: your name on the board, \"Other Lead\", cannot be mentioned \
                 whole in a post, so no one can address you by it. Rename: tower lead set R2 \
                 --name other-lead"
            ),
            "{text}"
        );
    }

    #[test]
    fn a_restarted_lead_is_attached_and_told_how_to_resume_by_source() {
        let (_dir, db, mut store) = board();
        store.attach_lead(RepoId(1), "sess-1").unwrap();
        // The lead skill cannot be invoked by the model (disable-model-invocation): a
        // session with no conversation arms its board waiter and asks the owner for it.
        let startup = "control-tower: this session is Catalogue, the lead of R1, and is \
                       attached. Arm your board waiter now: run tower lead unread R1, then \
                       tower lead wait R1 with Bash run_in_background. The lead skill is \
                       started by the owner: ask them to run /control-tower:lead R1 to resume \
                       leading R1 (it arms your forge waiter).";
        let resume = "control-tower: re-attached as Catalogue, the lead of R1; your waiters \
                      ended with the old session. Run tower lead unread R1, then tower lead \
                      wait R1 with Bash run_in_background, and arm your forge waiter (lead \
                      skill, New issues and idle).";
        // A compaction keeps the conversation as a summary: told what to re-read, the board,
        // and, with no board waiter running, how to arm its waiters (not that they ended).
        let compact = "control-tower: your context was just compacted; you are Catalogue, \
                       the lead of R1, still attached. The summary keeps the work, not your \
                       rules: before you go on, re-read the lead skill's Who you are table and \
                       Principles (skills/lead/SKILL.md in the control-tower plugin), the \
                       repo's SDLC, if it has one, the standing context of each open milestone \
                       (tower milestone show), and your memory.\n\
                       Board of R1 now:\n\
                       - open milestones: M1 MVP\n\
                       - no task in progress\n\
                       - unread: none\n\
                       Your board waiter is not running: run tower lead unread R1, then tower \
                       lead wait R1 with Bash run_in_background, and arm your forge waiter \
                       again if it ended (lead skill, New issues and idle).";
        // sess-1 is gone; each new session under the lead's name (any case) takes over. After
        // a /clear only the new id is listed: the old one has left.
        for (n, source, want) in [
            (2, "startup", startup),
            (3, "clear", startup),
            (4, "resume", resume),
            (5, "fork", resume),
            (6, "compact", compact),
        ] {
            let id = format!("sess-{n}");
            let lists = claude_lists(&[(&id, "Cat-Lead"), ("other", "dev-1")]);
            let reply = session_start(
                &db,
                &start(&id, source, Some("Cat-Lead")),
                None,
                None,
                || Ok(lists.clone()),
            );
            assert_eq!(context(reply.unwrap()).as_deref(), Some(want), "{source}");
            assert_eq!(attached(&mut store, 1), Some(id.clone()), "{source}");
        }
        // Attached, the Stop hook holds it while a post is unread.
        store
            .post(ThreadId(1), "dev-1", "status: while it restarted")
            .unwrap();
        let held = hook(&db, &input("sess-6")).unwrap().unwrap();
        assert!(
            held.contains("[T1] dev-1: status: while it restarted"),
            "{held}"
        );
        // A compaction with its board waiter still running: told so, not to arm them again.
        let _held = waiter_runs(&db, 1);
        let lists = claude_lists(&[("sess-6", "cat-lead")]);
        let reply = session_start(
            &db,
            &start("sess-6", "compact", Some("cat-lead")),
            None,
            None,
            || Ok(lists.clone()),
        );
        let said = context(reply.unwrap()).unwrap();
        assert!(
            said.starts_with("control-tower: your context was just compacted;")
                && said.ends_with(
                    "\n- unread: none\nYour board waiter and forge waiter still run \
                     (background commands outlive a compaction): do not arm them again."
                ),
            "{said}"
        );
        assert_eq!(attached(&mut store, 1).as_deref(), Some("sess-6"));
        // A /clear with its waiters still running (they outlive it): attached again, and
        // told not to arm them again.
        let lists = claude_lists(&[("sess-7", "cat-lead")]);
        let reply = session_start(
            &db,
            &start("sess-7", "clear", Some("cat-lead")),
            None,
            None,
            || Ok(lists.clone()),
        );
        assert_eq!(
            context(reply.unwrap()).as_deref(),
            Some(
                "control-tower: this session is Catalogue, the lead of R1, and is attached again \
                 after /clear. Your board waiter and forge waiter still run (background \
                 commands outlive /clear), so do not arm them again. If you need the lead \
                 skill again, ask the owner to run /control-tower:lead R1."
            )
        );
        assert_eq!(attached(&mut store, 1).as_deref(), Some("sess-7"));
        // A /clear or a compaction is the same process going on: should claude still list the
        // id it had before, the session is attached all the same, never taken for a fork.
        for (n, source) in [(8, "clear"), (9, "compact")] {
            let (old, id) = (format!("sess-{}", n - 1), format!("sess-{n}"));
            let lists = claude_lists(&[(&old, "cat-lead"), (&id, "cat-lead")]);
            let reply = session_start(
                &db,
                &start(&id, source, Some("cat-lead")),
                None,
                None,
                || Ok(lists.clone()),
            );
            assert!(
                !context(reply.unwrap())
                    .unwrap_or_default()
                    .contains("is not attached"),
                "{source}"
            );
            assert_eq!(attached(&mut store, 1), Some(id.clone()), "{source}");
        }
        // R2's lead was never touched.
        assert_eq!(attached(&mut store, 2), None);
    }

    /// Spec 3b: the SessionStart re-brief prints home, each joined repo with its piece
    /// milestones, and the joined-repo rules, and its commands are the ones with no repo,
    /// which cover every repo the lead leads. Before, a lead was told of its home repo only.
    #[test]
    fn a_lead_with_joined_repos_is_told_them_their_pieces_and_the_rules_when_it_starts() {
        let (_dir, db, mut store) = joined_board();
        // A task in progress in the piece on R2.
        let task = store.add_task(MilestoneId(2), "basket").unwrap();
        store.set_task_stage(task, Stage::InProgress).unwrap();
        // Outside the piece, on the same repo: never listed.
        let other = store.add_task(MilestoneId(3), "elsewhere").unwrap();
        store.set_task_stage(other, Stage::InProgress).unwrap();
        store
            .open_thread(&m(4), "qa-9-api", None, "API", "tested")
            .unwrap();
        store.post(ThreadId(1), "dev-1", "status: home").unwrap();
        let joined = format!(
            "You lead R1, your home repo, whole, and joined R2 for M2; R3 for M4. {JOINED_RULES}"
        );
        let startup = format!(
            "control-tower: this session is Catalogue, the lead of R1, R2 and R3, and is \
             attached. Arm your board waiter now: run tower lead unread, then tower lead wait \
             with Bash run_in_background. The lead skill is started by the owner: ask them to \
             run /control-tower:lead R1 to resume leading R1 (it arms your forge waiter).\n\
             {joined}"
        );
        let resume = format!(
            "control-tower: re-attached as Catalogue, the lead of R1, R2 and R3; your waiters \
             ended with the old session. Run tower lead unread, then tower lead wait with Bash \
             run_in_background, and arm your forge waiter (lead skill, New issues and idle).\n\
             {joined}"
        );
        let compact = format!(
            "control-tower: your context was just compacted; you are Catalogue, the lead of \
             R1, and of R2 and R3 it joined, still attached. The summary keeps the work, not \
             your rules: before you go on, re-read the lead skill's Who you are table and \
             Principles (skills/lead/SKILL.md in the control-tower plugin), the repo's SDLC, \
             if it has one, and each joined repo's own, the standing context of each open \
             milestone (tower milestone show), and your memory.\n\
             Board of R1 now:\n\
             - open milestones: M1 MVP\n\
             - no task in progress\n\
             Board of R2 now, your piece there (M2):\n\
             - open milestones: M2 Piece\n\
             - #1 basket: in progress, unassigned, no PR\n\
             Board of R3 now, your piece there (M4):\n\
             - open milestones: M4 Third\n\
             - no task in progress\n\
             Unread on your boards: 2 posts (1 on R1, 1 on R3), read them with tower lead \
             unread\n\
             Your board waiter is not running: run tower lead unread, then tower lead wait \
             with Bash run_in_background, and arm your forge waiter again if it ended (lead \
             skill, New issues and idle).\n\
             {joined}"
        );
        for (n, source, want) in [
            (2, "startup", &startup),
            (3, "resume", &resume),
            (4, "compact", &compact),
        ] {
            let id = format!("sess-{n}");
            let lists = claude_lists(&[(&id, "cat-lead")]);
            let reply = session_start(
                &db,
                &start(&id, source, Some("cat-lead")),
                None,
                None,
                || Ok(lists.clone()),
            );
            assert_eq!(
                context(reply.unwrap()).as_deref(),
                Some(want.as_str()),
                "{source}"
            );
            assert_eq!(attached(&mut store, 1), Some(id.clone()), "{source}");
        }
        // The rules it is told are the spec's, clause by clause.
        for clause in [
            "you work only the piece's milestones",
            "issues linked to them or found while working them",
            "do not triage or pick up the rest of its backlog",
            "no Backlog order thread",
            "goes to the owner once and is not worked",
            "follow that repo's own grant, quoted before use",
            "gh -R, git -C",
            "one forge waiter per joined repo",
            "start its workers on its main checkout",
            "goes on your home board",
            "the piece's tasks and milestones only",
            "the only session that writes to the owner",
        ] {
            assert!(JOINED_RULES.contains(clause), "{clause}");
        }
        // After a compaction its waiters still run only when every repo's lock is held.
        let ends = "do not arm them again.";
        let compacted = || {
            let lists = claude_lists(&[("sess-4", "cat-lead")]);
            let reply = session_start(
                &db,
                &start("sess-4", "compact", Some("cat-lead")),
                None,
                None,
                || Ok(lists.clone()),
            );
            context(reply.unwrap()).unwrap()
        };
        let _two = [1, 2].map(|repo| waiter_runs(&db, repo));
        let said = compacted();
        assert!(said.contains("Your board waiter is not running"), "{said}");
        let _third = waiter_runs(&db, 3);
        let said = compacted();
        assert!(
            said.contains(&format!("{ends}\n{joined}")) && !said.contains("is not running"),
            "{said}"
        );
    }

    #[test]
    fn a_compacted_lead_is_told_what_to_re_read_and_its_board_without_being_told_its_posts() {
        let (dir, db, mut store) = board();
        store.attach_lead(RepoId(1), "sess-1").unwrap();
        // R1's checkout has an SDLC.md, named by its path.
        let checkout = dir.path().join("catalogue");
        std::fs::create_dir_all(checkout.join(".git")).unwrap();
        std::fs::write(checkout.join("SDLC.md"), "steps").unwrap();
        store.set_repo(RepoId(1), Some(&checkout), None).unwrap();
        let checkout = checkout.canonicalize().unwrap();
        let task = |store: &mut Store, m, title, stage, who: Option<&str>, mr: Option<&str>| {
            let n = store.add_task(m, title).unwrap();
            if who.is_some() || mr.is_some() {
                let fields = crate::store::TaskFields {
                    assignee: who,
                    mr,
                    ..Default::default()
                };
                store.set_task(n, fields).unwrap();
            }
            if stage != Stage::Waiting {
                store.set_task_stage(n, stage).unwrap();
            }
            n
        };
        // R1: M1 MVP open; M3 Export open with no tasks; M4 Login done.
        let export = store.add_milestone("Export", "g", Some(RepoId(1))).unwrap();
        let login = store.add_milestone("Login", "g", Some(RepoId(1))).unwrap();
        let (mvp, other) = (MilestoneId(1), MilestoneId(2));
        task(
            &mut store,
            login,
            "Sign in",
            Stage::Done,
            Some("dev-1-auth"),
            None,
        );
        store.mark_milestone_done(login).unwrap();
        let mr = Some("!12 draft · pipeline running");
        let fuzzy = task(
            &mut store,
            mvp,
            "Fuzzy search",
            Stage::InProgress,
            Some("dev-3-search"),
            mr,
        );
        let sort = task(
            &mut store,
            mvp,
            "Fix sort",
            Stage::InProgress,
            Some("dev-5-sort"),
            None,
        );
        task(
            &mut store,
            mvp,
            "Paging",
            Stage::Waiting,
            Some("dev-6-page"),
            None,
        );
        // R2's task in progress is not R1's.
        task(
            &mut store,
            other,
            "Elsewhere",
            Stage::InProgress,
            Some("dev-9-x"),
            None,
        );
        // A standalone task of R1, in progress with no one on it.
        let notes = store
            .add_standalone_task("Release notes", Some(RepoId(1)))
            .unwrap();
        store.set_task_stage(notes, Stage::InProgress).unwrap();
        for text in ["status: one", "status: two"] {
            store.post(ThreadId(1), "dev-3-search", text).unwrap();
        }
        // A progress post is not among its unread: the count below stays 2.
        let (doing, _) = store
            .open_thread(
                &BoardOf::Milestone(mvp),
                "cat-lead",
                Some(fuzzy),
                "Fuzzy search",
                "you take it",
            )
            .unwrap();
        store
            .post_progress(doing, "dev-3-search", "step 1 of 2")
            .unwrap();
        let _held = waiter_runs(&db, 1);
        // dev-3-search is listed (in another case); dev-5-sort is not.
        let lists = claude_lists(&[("sess-2", "cat-lead"), ("w", "Dev-3-Search")]);
        let skill = Path::new("/plugins/control-tower/skills/lead/SKILL.md");
        let reply = session_start(
            &db,
            &start("sess-2", "compact", Some("cat-lead")),
            None,
            Some(skill),
            || Ok(lists.clone()),
        );
        let (path, sdlc) = (checkout.display(), checkout.join("SDLC.md"));
        let want = format!(
            "control-tower: your context was just compacted; you are Catalogue, the lead of R1 \
             ({path}), still attached. The summary keeps the work, not your rules: before you go \
             on, re-read the lead skill's Who you are table and Principles \
             (/plugins/control-tower/skills/lead/SKILL.md), the repo's SDLC ({}), the standing \
             context of each open milestone (tower milestone show), and your memory.\n\
             Board of R1 now:\n\
             - open milestones: M1 MVP, {export} Export\n\
             - {fuzzy} Fuzzy search: in progress, dev-3-search (live), PR !12 draft · pipeline \
             running\n\
             - {sort} Fix sort: in progress, dev-5-sort (gone), no PR\n\
             - {notes} Release notes: in progress, unassigned, no PR\n\
             - live workers: dev-3-search\n\
             - unread: 2 posts, read them with tower lead unread R1\n\
             Your board waiter and forge waiter still run (background commands outlive a \
             compaction): do not arm them again.",
            sdlc.display()
        );
        assert_eq!(context(reply.unwrap()), Some(want));
        assert_eq!(attached(&mut store, 1).as_deref(), Some("sess-2"));
        // Counted, never told: the Stop hook still names both posts.
        let held = hook(&db, &input("sess-2")).unwrap().unwrap();
        assert!(
            held.contains("[T1] dev-3-search: status: one")
                && held.contains("[T1] dev-3-search: status: two"),
            "{held}"
        );
    }

    #[test]
    fn a_compacted_lead_is_told_its_live_workers_and_its_blocked_tasks() {
        let (_dir, db, mut store) = board();
        store.attach_lead(RepoId(1), "sess-1").unwrap();
        // Blocked reads as blocked; the task beside it as in progress.
        let stuck = store.add_task(MilestoneId(1), "Stuck").unwrap();
        let moving = store.add_task(MilestoneId(1), "Moving").unwrap();
        for n in [stuck, moving] {
            store.set_task_stage(n, Stage::InProgress).unwrap();
        }
        store.block_task(stuck, "waiting on the vendor").unwrap();
        // R1's open threads: T1, and a second one dev-1-a posts on too (named once).
        let (second, _) = store
            .open_thread(
                &BoardOf::Milestone(MilestoneId(1)),
                "dev-1-a",
                None,
                "Two",
                "hi",
            )
            .unwrap();
        for author in ["dev-1-a", "gone-1", "Catalogue"] {
            store.post(ThreadId(1), author, "status").unwrap();
        }
        for i in 1..=COMPACT_TASKS {
            store.post(second, &format!("w{i}"), "status").unwrap();
        }
        // The same worker in another case is still named once, as first seen.
        store.post(second, "Dev-1-A", "status").unwrap();
        // Left out: a resolved thread's poster, and a poster on R2's board.
        let (done, _) = store
            .open_thread(
                &BoardOf::Milestone(MilestoneId(1)),
                "senior-1-a",
                None,
                "Old",
                "x",
            )
            .unwrap();
        store.resolve_thread(done, "senior-1-a", "passed").unwrap();
        store.post(ThreadId(2), "dev-9-r2", "status").unwrap();
        // Listed: all but gone-1; the lead under its session name and its display name.
        let mut sessions = vec![
            ("sess-2", "cat-lead".to_string()),
            ("s-name", "Catalogue".to_string()),
            ("s-dev", "DEV-1-A".to_string()),
            ("s-senior", "senior-1-a".to_string()),
            ("s-r2", "dev-9-r2".to_string()),
        ];
        let ws: Vec<String> = (1..=COMPACT_TASKS).map(|i| format!("w{i}")).collect();
        sessions.extend(ws.iter().map(|w| ("s-w", w.clone())));
        let pairs: Vec<(&str, &str)> = sessions.iter().map(|(s, n)| (*s, n.as_str())).collect();
        let lists = claude_lists(&pairs);
        let reply = session_start(
            &db,
            &start("sess-2", "compact", Some("cat-lead")),
            None,
            None,
            || Ok(lists.clone()),
        );
        let said = context(reply.unwrap()).unwrap();
        assert!(
            said.contains(&format!(
                "\n- {stuck} Stuck: blocked, unassigned, no PR\n- {moving} Moving: in progress, \
                 unassigned, no PR\n"
            )),
            "{said}"
        );
        let first: Vec<&str> = ws
            .iter()
            .take(COMPACT_TASKS - 1)
            .map(String::as_str)
            .collect();
        assert!(
            said.contains(&format!(
                "\n- live workers: dev-1-a, {} and 1 more\n- unread: ",
                first.join(", ")
            )),
            "{said}"
        );
        // With none of them listed, no line at all.
        let lists = claude_lists(&[("sess-3", "cat-lead")]);
        let reply = session_start(
            &db,
            &start("sess-3", "compact", Some("cat-lead")),
            None,
            None,
            || Ok(lists.clone()),
        );
        let said = context(reply.unwrap()).unwrap();
        assert!(!said.contains("live workers"), "{said}");
    }

    #[test]
    fn a_compacted_lead_with_ten_tasks_in_progress_is_told_of_all_and_with_eleven_of_one_more() {
        for (n, more) in [
            (COMPACT_TASKS, None),
            (
                COMPACT_TASKS + 1,
                Some("\n- and 1 more: tower milestone show M1\n"),
            ),
        ] {
            let (_dir, db, mut store) = board();
            store.attach_lead(RepoId(1), "sess-1").unwrap();
            for i in 1..=n {
                let task = store
                    .add_task(MilestoneId(1), &format!("Task {i}"))
                    .unwrap();
                store.set_task_stage(task, Stage::InProgress).unwrap();
            }
            let lists = claude_lists(&[("sess-2", "cat-lead")]);
            let reply = session_start(
                &db,
                &start("sess-2", "compact", Some("cat-lead")),
                None,
                None,
                || Ok(lists.clone()),
            );
            let said = context(reply.unwrap()).unwrap();
            let shown = (said.lines())
                .filter(|l| l.contains(": in progress, unassigned, no PR"))
                .count();
            assert_eq!(shown, COMPACT_TASKS, "{n}: {said}");
            match more {
                Some(line) => assert!(said.contains(line), "{n}: {said}"),
                None => assert!(!said.contains(" more: "), "{n}: {said}"),
            }
        }
    }

    #[test]
    fn a_compacted_lead_is_told_of_ten_tasks_in_progress_and_where_the_rest_are() {
        let (_dir, db, mut store) = board();
        store.attach_lead(RepoId(1), "sess-1").unwrap();
        // 12 in M1, then one in M3 and one standalone: the last two of M1 are hidden with
        // them, and each place holding a hidden one is named once, M1 the first.
        let tasks: Vec<TaskId> = (1..=COMPACT_TASKS + 2)
            .map(|i| {
                let n = store
                    .add_task(MilestoneId(1), &format!("Task {i}"))
                    .unwrap();
                store.set_task_stage(n, Stage::InProgress).unwrap();
                n
            })
            .collect();
        let later = store.add_milestone("Later", "g", Some(RepoId(1))).unwrap();
        let n = store.add_task(later, "In M3").unwrap();
        store.set_task_stage(n, Stage::InProgress).unwrap();
        let n = store.add_standalone_task("Alone", Some(RepoId(1))).unwrap();
        store.set_task_stage(n, Stage::InProgress).unwrap();
        let lists = claude_lists(&[("sess-2", "cat-lead")]);
        let reply = session_start(
            &db,
            &start("sess-2", "compact", Some("cat-lead")),
            None,
            None,
            || Ok(lists.clone()),
        );
        let said = context(reply.unwrap()).unwrap();
        let shown: Vec<&str> = (said.lines())
            .filter(|l| l.contains(": in progress, unassigned, no PR"))
            .collect();
        assert_eq!(shown.len(), COMPACT_TASKS, "{said}");
        let last = tasks[COMPACT_TASKS - 1];
        assert!(
            said.contains(&format!("- {last} Task {COMPACT_TASKS}: in progress")),
            "{said}"
        );
        assert!(
            !said.contains(&format!("Task {}:", COMPACT_TASKS + 1)),
            "{said}"
        );
        assert!(
            said.contains(&format!(
                "\n- and 4 more: tower milestone show M1, tower milestone show {later}, tower \
                 repo show R1\n- unread: none\n"
            )),
            "{said}"
        );
    }

    #[test]
    fn a_session_that_attaches_outside_the_terminal_is_told_so_and_no_other_is() {
        let (_dir, db, mut store) = board();
        store.attach_lead(RepoId(1), "sess-1").unwrap();
        let notice = Some("outside: the board cannot see your workers.");
        let never = || -> Result<String> { panic!("claude was asked") };
        // A session no lead is registered under: told nothing, notice or not.
        let reply = session_start(
            &db,
            &start("sess-9", "startup", Some("dev-4")),
            notice,
            None,
            never,
        );
        assert_eq!(reply.unwrap(), None);
        // A second session under the lead's name while the attached one runs: not attached,
        // so not told.
        let lists = claude_lists(&[("sess-1", "cat-lead"), ("sess-2", "cat-lead")]);
        let reply = session_start(
            &db,
            &start("sess-2", "fork", Some("cat-lead")),
            notice,
            None,
            || Ok(lists.clone()),
        );
        let said = context(reply.unwrap()).unwrap();
        assert!(
            said.contains("is not attached") && !said.contains("outside"),
            "{said}"
        );
        // Attached: told after the rest, on its own line.
        let lists = claude_lists(&[("sess-2", "cat-lead")]);
        let reply = session_start(
            &db,
            &start("sess-2", "resume", Some("cat-lead")),
            notice,
            None,
            || Ok(lists.clone()),
        );
        let said = context(reply.unwrap()).unwrap();
        assert!(
            said.starts_with("control-tower: re-attached as Catalogue")
                && said.ends_with("(lead skill, New issues and idle).\noutside: the board cannot see your workers."),
            "{said}"
        );
        assert_eq!(attached(&mut store, 1).as_deref(), Some("sess-2"));
        // A compaction with its board waiter running: told after the rest, on its own line.
        let _held = waiter_runs(&db, 1);
        let lists = claude_lists(&[("sess-3", "cat-lead")]);
        let reply = session_start(
            &db,
            &start("sess-3", "compact", Some("cat-lead")),
            notice,
            None,
            || Ok(lists.clone()),
        );
        let said = context(reply.unwrap()).unwrap();
        assert!(
            said.starts_with("control-tower: your context was just compacted;")
                && said.ends_with(
                    "do not arm them again.\noutside: the board cannot see your workers."
                ),
            "{said}"
        );
        assert_eq!(attached(&mut store, 1).as_deref(), Some("sess-3"));
    }

    #[test]
    fn a_starting_session_claude_does_not_list_yet_is_asked_for_again() {
        let (_dir, db, mut store) = board();
        // Listed only from the third ask: still attached, after two waits.
        let asked = std::cell::Cell::new(0);
        let lists = claude_lists(&[("sess-2", "cat-lead")]);
        let agents = || {
            asked.set(asked.get() + 1);
            Ok(if asked.get() < 3 {
                "[]".to_string()
            } else {
                lists.clone()
            })
        };
        let reply = session_start(
            &db,
            &start("sess-2", "startup", Some("cat-lead")),
            None,
            None,
            agents,
        );
        assert!(context(reply.unwrap()).unwrap().ends_with(
            "ask them to run /control-tower:lead R1 to resume leading R1 (it arms your forge \
             waiter)."
        ));
        assert_eq!(asked.get(), 3);
        assert_eq!(attached(&mut store, 1).as_deref(), Some("sess-2"));
        // Never listed: asked LISTED_TRIES times, then refused.
        asked.set(0);
        let never = || {
            asked.set(asked.get() + 1);
            Ok("[]".to_string())
        };
        let err = session_start(
            &db,
            &start("sess-3", "startup", Some("cat-lead")),
            None,
            None,
            never,
        );
        assert!(
            err.unwrap_err()
                .to_string()
                .contains("lists no session sess-3")
        );
        assert_eq!(asked.get(), LISTED_TRIES);
        assert_eq!(attached(&mut store, 1).as_deref(), Some("sess-2"));
    }

    #[test]
    fn a_session_claude_does_not_list_under_the_name_or_a_second_live_one_is_not_attached() {
        let (_dir, db, mut store) = board();
        store.attach_lead(RepoId(1), "sess-1").unwrap();
        // Claude lists this session under another name: refused, as tower lead attach is.
        let lists = claude_lists(&[("sess-2", "something else")]);
        let err = session_start(
            &db,
            &start("sess-2", "startup", Some("cat-lead")),
            None,
            None,
            || Ok(lists.clone()),
        )
        .unwrap_err();
        assert!(err.to_string().contains("not \"cat-lead\""), "{err}");
        // Not listed at all: refused too. Claude failing: its error, for the caller.
        let err = session_start(
            &db,
            &start("sess-2", "startup", Some("cat-lead")),
            None,
            None,
            || Ok("[]".into()),
        )
        .unwrap_err();
        assert!(err.to_string().contains("lists no session sess-2"), "{err}");
        let err = session_start(
            &db,
            &start("sess-2", "startup", Some("cat-lead")),
            None,
            None,
            || anyhow::bail!("claude agents failed"),
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "claude agents failed");
        assert_eq!(attached(&mut store, 1).as_deref(), Some("sess-1"));
        // The attached session still runs and a second one starts under its name (a fork):
        // the lead keeps its session, and the second is told it is not the attached one.
        let lists = claude_lists(&[("sess-1", "cat-lead"), ("sess-2", "cat-lead")]);
        let reply = session_start(
            &db,
            &start("sess-2", "fork", Some("cat-lead")),
            None,
            None,
            || Ok(lists.clone()),
        );
        assert_eq!(
            context(reply.unwrap()).as_deref(),
            Some(
                "control-tower: this session is named cat-lead, the session of Catalogue, the \
                 lead of R1, but the lead's attached Claude session sess-1 is still running, \
                 so this one is not attached: do not arm the lead's board waiter here."
            )
        );
        assert_eq!(attached(&mut store, 1).as_deref(), Some("sess-1"));
        // Once sess-1 has ended, the same start takes over.
        let lists = claude_lists(&[("sess-2", "cat-lead")]);
        let reply = session_start(
            &db,
            &start("sess-2", "fork", Some("cat-lead")),
            None,
            None,
            || Ok(lists.clone()),
        );
        assert!(
            context(reply.unwrap())
                .unwrap()
                .starts_with("control-tower: re-attached")
        );
        assert_eq!(attached(&mut store, 1).as_deref(), Some("sess-2"));
    }

    #[test]
    fn a_lead_with_no_attached_session_is_not_listening_after_a_grace() {
        let (_dir, db, mut store) = board();
        // Neither lead attached; R2's has its waiter running.
        let r2 = waiter_runs(&db, 2);
        let mut unheard = HashMap::new();
        let list = agents(&[("sess-x", "idle")]);
        let mut look = |store: &mut Store, now: i64| {
            check_leads(store, &db, || Ok(list.clone()), now, &mut unheard)
        };
        // First seen at 100, with no listener: within the grace, nothing.
        assert!(look(&mut store, 100).is_empty());
        assert!(look(&mut store, 100 + NO_SESSION_GRACE - 1).is_empty());
        assert!(items(&mut store).is_empty());
        // Past it: R1's lead is not listening, once; R2's, with its waiter, never.
        assert_eq!(
            look(&mut store, 100 + NO_SESSION_GRACE),
            [
                "Catalogue, the lead of R1, is not listening (no Claude session is attached to \
                 it (tower lead attach)); told the owner in T3"
            ]
        );
        assert_eq!(
            items(&mut store),
            [
                "@manager Catalogue, the lead of R1, is not listening: no board waiter runs and \
                 no Claude session is attached to it (tower lead attach), so posts on R1 wait \
                 until it next looks. If a session leads R1, it arms one with tower lead wait \
                 R1, run with Bash run_in_background; if nobody leads R1 any more, take the \
                 lead off with tower lead remove R1."
            ]
        );
        assert!(look(&mut store, 100 + 2 * NO_SESSION_GRACE).is_empty());
        // Its waiter runs: the episode ends, and the grace starts afresh after.
        let r1 = waiter_runs(&db, 1);
        assert_eq!(
            look(&mut store, 2000),
            ["Catalogue, the lead of R1, listens again; resolved T3"]
        );
        drop(r1);
        assert!(look(&mut store, 2001).is_empty());
        assert!(look(&mut store, 2001 + NO_SESSION_GRACE - 1).is_empty());
        // Attached, it is checked by its Claude session instead, and its grace is forgotten:
        // detached again later, the grace starts from then.
        store.attach_lead(RepoId(1), "sess-1").unwrap();
        let list = agents(&[("sess-1", "busy")]);
        assert!(check_leads(&mut store, &db, || Ok(list.clone()), 3000, &mut unheard).is_empty());
        assert!(unheard.is_empty());
        drop(r2);
    }

    #[test]
    fn a_new_lead_on_a_repo_gets_its_own_grace() {
        let (_dir, db, mut store) = board();
        let _r2 = waiter_runs(&db, 2);
        let mut unheard = HashMap::new();
        let list = agents(&[("sess-x", "idle")]);
        let mut look = |store: &mut Store, now: i64| {
            check_leads(store, &db, || Ok(list.clone()), now, &mut unheard)
        };
        let raised = "Next, the lead of R1, is not listening (no Claude session is attached to it \
                      (tower lead attach)); told the owner in T3";
        // R1's lead, first seen at 100, is taken off inside its grace, and a new lead is
        // registered on R1 before the next look: the new one's grace starts at that look.
        assert!(look(&mut store, 100).is_empty());
        store.remove_lead(RepoId(1), "gone").unwrap();
        store
            .add_lead(RepoOf::Repo(RepoId(1)), "Next", "next-lead", None)
            .unwrap();
        assert!(look(&mut store, 100 + NO_SESSION_GRACE).is_empty());
        assert!(look(&mut store, 100 + 2 * NO_SESSION_GRACE - 1).is_empty());
        assert_eq!(look(&mut store, 100 + 2 * NO_SESSION_GRACE), [raised]);
        // Taken off, a look with no lead on R1, then the same session registered again: a
        // fresh grace too, from its first look.
        store.remove_lead(RepoId(1), "gone").unwrap();
        assert!(look(&mut store, 5000).is_empty());
        store
            .add_lead(RepoOf::Repo(RepoId(1)), "Next", "next-lead", None)
            .unwrap();
        assert!(look(&mut store, 5001).is_empty());
        assert!(look(&mut store, 5001 + NO_SESSION_GRACE - 1).is_empty());
        assert_eq!(look(&mut store, 5001 + NO_SESSION_GRACE).len(), 1);
    }
}
