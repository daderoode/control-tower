use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use control_tower::board::{
    BoardOf, Colour, Lead, Milestone, MilestoneId, RepoId, RepoOf, Stage, Task, TaskId, Thread,
    ThreadId, Ticket, ago, ordered_threads, refuse_owner,
};
use control_tower::deliver::check_asker;
use control_tower::listen::Cover;
use control_tower::store::{
    MilestoneFields, Moved, Removed, RepoDetails, SCHEMA_VERSION, Store, TaskFields, TaskRemoved,
    board_path,
};
use control_tower::terminal::{self, Answer, Here, Shown};

/// The control-tower board: repos, their leads, milestones and tasks, and the dashboard.
///
/// The board is one SQLite file per machine, `~/.local/state/control-tower/board.db`, or the
/// file `TOWER_DB` names.
#[derive(Parser)]
#[command(name = "tower", version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Repos on the board: each a git repository, named by its main checkout. Every
    /// milestone and standalone task belongs to one, and its lead and message board are
    /// the repo's.
    #[command(subcommand)]
    Repo(RepoCommand),
    /// Milestones on the board.
    #[command(subcommand)]
    Milestone(MilestoneCommand),
    /// Leads on the board: one lead per repo.
    #[command(subcommand)]
    Lead(LeadCommand),
    /// Tasks on the board.
    #[command(subcommand)]
    Task(TaskCommand),
    /// Subtasks of a task, one level only. Move one with tower task stage.
    #[command(subcommand)]
    Subtask(SubtaskCommand),
    /// Threads on a repo's message board.
    #[command(subcommand)]
    Thread(ThreadCommand),
    /// Workers a lead starts and closes in its terminal: in Rex (REX_SESSION is set), as
    /// tabs and splits of the lead's session; outside Rex, as tabs and splits in Ghostty.
    #[command(subcommand)]
    Worker(WorkerCommand),
    /// Post a message to an open thread.
    Post {
        /// The thread, like T3.
        thread: ThreadId,
        /// Who posts it, like dev-2, senior, qa or the lead's session name (quoted when it has
        /// spaces); never
        /// manager, which only the owner posts as, from the dashboard.
        #[arg(long)]
        by: String,
        /// Up to 4000 characters; may span lines. A lone "-" reads the message from stdin
        /// instead, so text starting with "-" is never taken for an option.
        text: String,
        /// Post it as a progress post: the doing line of the task the thread is linked to,
        /// where its thread stands on the board, until a later one. Plain posts never are.
        /// A progress post wakes no lead and is not among its unread posts, so a question,
        /// a finding or done is a plain or --handoff post.
        #[arg(long)]
        progress: bool,
        /// Post it as a hand-off post: the work now waits on the lead (a done post, or one
        /// saying it waits on the lead). While it is the assignee's latest post on its task,
        /// the watch does not nudge the assignee for being stopped. Only in a thread linked
        /// to a task; not with --progress.
        #[arg(long, conflicts_with = "progress")]
        handoff: bool,
    },
    /// Open the dashboard (q or Ctrl-C closes it).
    Ui,
    /// The Rex key's dashboard tab, run by rex/control-tower.lua's tower_space action: from
    /// the dashboard's tab, print the tab the key was last pressed in outside it; from any
    /// other, remember that tab and print the dashboard's, opening one in the key's session
    /// when there is none. Prints the place to show as JSON ({"session_id", "window_id"}),
    /// or {} with why on stderr.
    Space {
        /// The Rex session the key was pressed in.
        #[arg(long)]
        session: String,
        /// The Rex block the key was pressed in.
        #[arg(long)]
        block: String,
    },
    /// The Rex key's popup, run by rex/control-tower.lua's tower_popup action: open the
    /// dashboard in a popup over the key's tab, 85% of it each way; Esc at its top level or
    /// q closes it.
    Popup {
        /// The Rex session the key was pressed in.
        #[arg(long)]
        session: String,
        /// The Rex block the key was pressed in.
        #[arg(long)]
        block: String,
    },
    /// Watch for stuck workers until SIGTERM or Ctrl-C: every 20 s, read the board and the
    /// live Claude sessions (Rex's while rex is found and answers, else Claude Code's session
    /// list; a task's assignee is its worker's Claude session name), nudge a worker that
    /// stopped or went silent, and post system flags in the task's thread. Logs one line per
    /// action to stderr. TOWER_REX names the rex executable (default rex in $REX_BIN_DIR,
    /// else on the PATH); TOWER_CLAUDE names claude, which also relays posts and nudges to
    /// workers (claude -p -n control-tower).
    Watch,
    /// Bring a board written by an older tower up to this tower's schema.
    Upgrade,
}

#[derive(Subcommand)]
enum RepoCommand {
    /// Add a repo by its main checkout and print its id.
    Add {
        /// The main checkout: an absolute path to a directory with a .git directory (not a
        /// linked worktree).
        path: PathBuf,
        /// Its forge link: an http or https URL.
        #[arg(long)]
        link: Option<String>,
    },
    /// Set a repo's main checkout or forge link, each replacing the one stored: for example
    /// on a repo the schema 14 upgrade made, which has no path yet.
    Set {
        /// The repo, like R2.
        repo: RepoId,
        /// Its main checkout, by the rules of add.
        #[arg(long)]
        path: Option<PathBuf>,
        /// Its forge link: an http or https URL.
        #[arg(long)]
        link: Option<String>,
    },
    /// List every repo, one per line: its id, main checkout, lead, milestones and standalone
    /// tasks; then, on one line, the milestones and standalone tasks in no repo yet. For
    /// example, to find the repos the schema 14 upgrade made, one per old lead, which have
    /// no path yet, and what it left in no repo.
    List,
    /// Print a repo: its path, forge link, lead, milestones, standalone tasks and threads.
    Show {
        /// The repo, like R2.
        repo: RepoId,
    },
    /// Remove a repo that holds no milestones or standalone tasks (move them first with
    /// tower milestone set --repo or tower task set --repo), with its lead and the threads
    /// left on its board, their messages and inbox items, and say what went. For example,
    /// an empty repo the schema 14 upgrade made for an old lead.
    Remove {
        /// The repo, like R2.
        repo: RepoId,
    },
}

#[derive(Subcommand)]
enum MilestoneCommand {
    /// Add a milestone and print its id.
    Add {
        /// One line, up to 200 characters.
        title: String,
        /// The milestone's one-line goal.
        #[arg(long)]
        goal: String,
        /// The repo it belongs to, like R2; without it the milestone has no repo, and so no
        /// lead, until tower milestone set --repo.
        #[arg(long)]
        repo: Option<RepoId>,
    },
    /// Mark a milestone Done, as its lead does once every one of its tasks is Done. It shows
    /// In progress on its own once any task has started.
    Done {
        /// The milestone, like M2.
        milestone: MilestoneId,
    },
    /// Set a milestone's title, goal and details: any of its title, goal, standing context,
    /// spec, tracker link and repo, each replacing the one stored. Moving it to another repo
    /// takes the threads about it and its tasks along.
    Set {
        /// The milestone, like M2.
        milestone: MilestoneId,
        /// Its title. One line, up to 200 characters.
        #[arg(long)]
        title: Option<String>,
        /// Its one-line goal, up to 200 characters.
        #[arg(long)]
        goal: Option<String>,
        /// What to do when picking it up, for this milestone only. Plain text, line breaks
        /// allowed, up to 2000 characters.
        #[arg(long)]
        context: Option<String>,
        /// The spec it came from, like "docs/specs/first-shop-pages.md". One line, up to 200 characters.
        #[arg(long)]
        spec: Option<String>,
        /// Its ticket in a tracker: an http or https URL.
        #[arg(long)]
        link: Option<String>,
        /// The repo it belongs to, like R2.
        #[arg(long)]
        repo: Option<RepoId>,
    },
    /// Print a milestone with its details, its tasks and its threads (open first, then
    /// resolved, each newest activity first).
    Show {
        /// The milestone, like M2.
        milestone: MilestoneId,
    },
}

#[derive(Subcommand)]
enum LeadCommand {
    /// Register the lead of a repo, its home repo. A repo has one lead; a session that
    /// already leads a repo is refused, and joins another with tower lead join.
    Add {
        /// The repo it leads, like R2, or a milestone of it, like M2.
        repo: RepoOf,
        /// The name shown in the tree, like catalogue-lead: one a post can mention whole
        /// (ASCII letters, digits, "-" and "_", ending in a letter or digit).
        #[arg(long)]
        name: String,
        /// The Claude session name workers message the lead by, like catalogue-lead: as
        /// mentionable as the name.
        #[arg(long)]
        session: String,
        /// One of blue, purple, orange, teal, pink, green; the next free one if not given.
        #[arg(long)]
        colour: Option<Colour>,
    },
    /// Change a lead, on every repo it leads: any of its name, session and colour, by the same rules as
    /// add (for example after its Claude session was restarted under a new name). The
    /// repo's threads stay: the board is the repo's.
    Set {
        /// The repo it leads, like R2, or a milestone of it, like M2.
        repo: RepoOf,
        /// A new name shown in the tree: one a post can mention whole, like checkout-lead.
        #[arg(long)]
        name: Option<String>,
        /// A new Claude session name, as mentionable as the name.
        #[arg(long)]
        session: Option<String>,
        /// A new colour: blue, purple, orange, teal, pink or green.
        #[arg(long)]
        colour: Option<Colour>,
    },
    /// Take a repo's lead off the board, for a lead nobody runs any more: the repo, its
    /// milestones, tasks and threads stay for the next lead (tower lead add). Refused while
    /// a board waiter for the repo runs, as a session still leads it then, and while the
    /// lead still leads repos it joined: it leaves each first (tower lead leave).
    Remove {
        /// The repo it leads, like R2, or a milestone of it, like M2.
        repo: RepoOf,
    },
    /// Join another repo for a piece of work, beside the home repo, on the owner's words:
    /// the lead runs it from its own Claude session. The repo must have no lead. It posts
    /// the owner's words on that repo's board and records the piece: the milestones named,
    /// the only ones of that repo the lead works. The lead's board waiter with no repo
    /// (tower lead wait) covers the joined repo from its next look, with no re-arm.
    Join {
        /// The repo to join, like R2.
        repo: RepoId,
        /// A milestone of that repo in the piece, like M4; repeat it for each.
        #[arg(long = "milestone")]
        milestones: Vec<MilestoneId>,
        /// The owner's words asking for the join, quoted as they were said.
        #[arg(long)]
        said: Option<String>,
    },
    /// Leave a repo the lead joined, once its piece there is finished, from the lead's own
    /// Claude session: refused from any other, and while a
    /// piece milestone is not Done, a piece task is assigned, a post on that repo's board is
    /// unread or a thread on the piece is open, naming each, and for the home repo. The
    /// board posts the leave to the owner on that repo's board; the lead keeps its name, and
    /// the repo has no lead until one starts there or joins it.
    Leave {
        /// The joined repo to leave, like R2.
        repo: RepoId,
    },
    /// Record the lead's Claude session, so its Stop hook knows it is the lead and the
    /// watch can tell whether it is listening. The lead runs it from its own Claude
    /// session's Bash, at start and after a restart, once its board waiter runs: it reads
    /// CLAUDE_CODE_SESSION_ID, and refuses unless `claude agents --json` lists that session
    /// under the session name the lead registered. A session outside the terminal the
    /// board's team runs in (Rex: no REX_SESSION) is attached all the same, and told what
    /// the board does not see from there.
    /// A lead whose name or session a post cannot mention whole is told how to rename.
    Attach {
        /// The repo it leads, like R2, or a milestone of it, like M2.
        repo: RepoOf,
    },
    /// The lead's board waiter: wait until a post on the lead's board is unread, then print
    /// one line saying how many and end, telling nothing. Ends at once when posts are
    /// unread already. A progress post (tower post --progress) is never unread, so it never
    /// ends a waiter. The lead runs it with Claude Code's Bash run_in_background, so its
    /// end wakes the lead only when there is something to read: then tower lead unread, and
    /// arm it again in the same turn. One listener per repo, the newest: a new one stops the
    /// one before it, waiter or stream. One waiter holds the lock of every repo it covers.
    Wait {
        /// One repo it leads, like R2, or a milestone of it, like M2, to wait on that board
        /// alone. With none, every repo the lead leads, read afresh on every look, so a join
        /// or a leave needs no re-arm: run from the lead's own attached Claude session.
        repo: Option<RepoOf>,
    },
    /// Print one line per post on the lead's board it has not been told of (thread, task,
    /// author and first words), and count them as told; nothing when there are none.
    /// Progress posts are not among them: they are on the board and in thread show. Then,
    /// when a board waiter for the repo already runs, one line saying so: do not arm
    /// another.
    Unread {
        /// One repo it leads, like R2, or a milestone of it, like M2. With none, every repo
        /// the lead leads, a post outside its piece on a joined repo marked as such: run
        /// from the lead's own attached Claude session.
        repo: Option<RepoOf>,
    },
    /// The lead's Claude Code hooks (run by the control-tower plugin, not by hand): reads
    /// the hook's JSON on stdin. Stop: for the session a lead attached, blocks the end of
    /// its turn while posts on its board are unread, naming them, and counts a turn it lets
    /// end with no board waiter running (not one it holds), for the watch's "Lead not
    /// listening" check. StopFailure: a turn of that session that ended on an API error is
    /// counted the same way, never told and nothing printed; a turn the user interrupts
    /// runs no hook and is not counted. SessionStart: a session
    /// named as a lead's registered session is attached again (as tower lead attach would)
    /// and told how to resume leading, and, outside the team's terminal (Rex: no
    /// REX_SESSION), what the board does not see from there. Any other session passes, and
    /// so does every hook in tower's own relay (TOWER_RELAY set), whatever its name.
    Hook,
}

#[derive(Subcommand)]
enum TaskCommand {
    /// Add a task under a milestone, or a standalone task without --milestone, and print
    /// its id.
    Add {
        /// One line, up to 200 characters.
        title: String,
        /// The milestone it belongs to, like M2; without it the task is standalone, until it
        /// is handed to a lead with tower task hand.
        #[arg(long, conflicts_with = "repo")]
        milestone: Option<MilestoneId>,
        /// For a standalone task: the repo it belongs to, like R2.
        #[arg(long)]
        repo: Option<RepoId>,
        /// Its ticket in a tracker: an http or https URL. A forge issue, merge request or
        /// pull request must be in the task's repo, the project its forge link names.
        #[arg(long)]
        link: Option<String>,
    },
    /// Hand a standalone task, with its subtasks, to a lead: it moves under the lead's
    /// milestone, which takes back that milestone's Done mark.
    Hand {
        /// The standalone task, like 12 (or "#12", quoted).
        task: TaskId,
        /// The milestone of the lead it goes to, like M2; it must have a lead.
        milestone: MilestoneId,
    },
    /// Move a task or subtask to a stage: waiting, in-progress or done.
    Stage {
        /// The task or subtask, like 12 (or "#12", quoted).
        task: TaskId,
        /// waiting, in-progress or done.
        stage: Stage,
        /// With done: who moved it, like the lead's session name. A done card with no
        /// assignee says "done by lead" when it was the milestone's lead.
        #[arg(long)]
        by: Option<String>,
    },
    /// Set a task's details: any of its description, standing context, tracker link, MR line,
    /// assignee and, for a standalone task, repo, each replacing the one stored. Not for
    /// subtasks.
    Set {
        /// The task, like 12 (or "#12", quoted).
        task: TaskId,
        /// What and why. Plain text, line breaks allowed, up to 2000 characters.
        #[arg(long)]
        description: Option<String>,
        /// What to do when picking it up, for this task only. As --description.
        #[arg(long)]
        context: Option<String>,
        /// Its ticket in a tracker: an http or https URL. A forge issue, merge request or
        /// pull request must be in the task's repo, the project its forge link names.
        #[arg(long)]
        link: Option<String>,
        /// Its merge or pull request and pipeline, like "!44 draft into feat/bookmarks ·
        /// pipeline running". One line, up to 200 characters.
        #[arg(long)]
        mr: Option<String>,
        /// Who is on it, by name. One line, up to 200 characters. To clear it, use tower
        /// task unassign N.
        #[arg(long)]
        assignee: Option<String>,
        /// For a standalone task: the repo it belongs to, like R2, for example one the
        /// schema 14 upgrade left in no repo (tower repo list names them). A milestone's
        /// task is in its milestone's repo. A task with threads moves only to a repo with a
        /// lead.
        #[arg(long)]
        repo: Option<RepoId>,
    },
    /// Take a task's assignee away: its card says "unassigned" again.
    Unassign {
        /// The task, like 12 (or "#12", quoted).
        task: TaskId,
    },
    /// Remove an abandoned standalone task, with its subtasks, criteria and threads (with
    /// their messages), and say what went, so its repo can be removed. Refused for a
    /// milestone's task or a subtask, while it has an assignee, and while another task is
    /// blocked by it.
    Remove {
        /// The standalone task, like 12 (or "#12", quoted).
        task: TaskId,
    },
    /// Flag a task as blocked, with why: the tree shows "!" on it and its lead "N blocked".
    /// Blocking a blocked task replaces the reason; moving it to done clears the flag. Not
    /// for subtasks or done tasks; not blocked-by.
    Block {
        /// The task, like 12 (or "#12", quoted).
        task: TaskId,
        /// Why it is stuck, shown as "blocked: <reason>" where its thread stands on the board
        /// (its card shows a "!"). One line, up to 200 characters.
        reason: String,
    },
    /// Clear a task's blocked flag.
    Unblock {
        /// The task, like 12 (or "#12", quoted).
        task: TaskId,
    },
    /// Print a task with its details (a standalone task's repo among them), criteria, what it
    /// is blocked by, subtasks and the threads linked to it (open first, then resolved, each
    /// newest activity first).
    Show {
        /// The task, like 12 (or "#12", quoted).
        task: TaskId,
    },
    /// A task's acceptance criteria, numbered from 1 in the order added.
    #[command(subcommand)]
    Criterion(CriterionCommand),
    /// The other tasks a task waits for.
    #[command(subcommand, name = "blocked-by")]
    BlockedBy(BlockedByCommand),
}

#[derive(Subcommand)]
enum CriterionCommand {
    /// Add an acceptance criterion, not met yet, and print its number.
    Add {
        /// The task, like 12.
        task: TaskId,
        /// One line, up to 200 characters; a task has each criterion once.
        text: String,
    },
    /// Mark a criterion met.
    Check {
        /// The task, like 12.
        task: TaskId,
        /// The criterion's number, from 1, as tower task show lists them.
        number: usize,
    },
    /// Mark a criterion not met again.
    Uncheck {
        /// The task, like 12.
        task: TaskId,
        /// The criterion's number, from 1.
        number: usize,
    },
    /// Remove a criterion; the ones after it move up a number.
    Remove {
        /// The task, like 12.
        task: TaskId,
        /// The criterion's number, from 1.
        number: usize,
    },
}

#[derive(Subcommand)]
enum BlockedByCommand {
    /// Record that a task waits for another task.
    Add {
        /// The task that waits, like 12.
        task: TaskId,
        /// The task it waits for, like 9.
        other: TaskId,
    },
    /// Record that a task no longer waits for another.
    Remove {
        /// The task that waited, like 12.
        task: TaskId,
        /// The task it waited for, like 9.
        other: TaskId,
    },
}

#[derive(Subcommand)]
enum SubtaskCommand {
    /// Add a subtask under a task and print its id. A subtask cannot have subtasks: ask the
    /// lead for a new task instead. Subtasks never count towards the milestone's percentage.
    Add {
        /// One line, up to 200 characters.
        title: String,
        /// The task it belongs to, like 12 (or "#12", quoted).
        #[arg(long)]
        task: TaskId,
    },
}

#[derive(Subcommand)]
enum ThreadCommand {
    /// Open a thread on a repo's message board with its opening message, and print its id.
    New {
        /// Whose board: a milestone, like M2, for a thread about it on its repo's board, or
        /// a lead's session name, for a thread about the whole repo.
        board: BoardOf,
        /// Who starts it, like dev-2, senior, qa or the lead's session name; never
        /// manager.
        #[arg(long)]
        by: String,
        /// The task it belongs to, a task of that repo, like 12.
        #[arg(long)]
        task: Option<TaskId>,
        /// The thread's title, one line, up to 200 characters.
        title: String,
        /// The opening message: up to 4000 characters; may span lines.
        message: String,
    },
    /// Resolve an open thread with evidence, posted as its last message. A resolved thread
    /// takes no more messages.
    Resolve {
        /// The thread, like T3.
        thread: ThreadId,
        /// Who resolves it; never manager.
        #[arg(long)]
        by: String,
        /// What shows it is resolved, like "12 books on all three sizes": up to 4000
        /// characters; may span lines.
        evidence: String,
    },
    /// Print a thread: its title, status, task, board and who started it, then every
    /// message, oldest first, each in full.
    Show {
        /// The thread, like T3.
        thread: ThreadId,
    },
}

#[derive(Subcommand)]
enum WorkerCommand {
    /// Start a worker in a tab of its own or as a split beside another, and print its
    /// handle as JSON ({"handle":"..."}). In Rex it takes no focus. Ghostty starts nothing
    /// without focus: a tab opens in the lead's Ghostty window and the lead's tab is
    /// selected again, and a lead not in Ghostty gets a new window, which takes focus; a
    /// split takes the focus in its tab. Refuses a name a live
    /// Claude session already has, ignoring case. Then waits up to 30 s for Claude Code's
    /// session list to name it, and fails when it does not: the handle is printed either way.
    Start {
        /// Its Claude session name (claude -n), like dev-119-deliver: the name it posts
        /// under and is found by. Not empty, and not starting with a dash.
        name: String,
        /// The folder it starts in, one Claude trusts: a worktree, or a folder of its own.
        /// A relative one is taken from the current folder.
        #[arg(long)]
        dir: PathBuf,
        /// The new tab's label, like "#119 deliver"; without it, the name. Not empty, and
        /// not starting with a dash.
        #[arg(long, conflicts_with = "beside")]
        label: Option<String>,
        /// Start it as a split to the right of this worker's pane, by the handle that
        /// worker's start printed, in place of a tab of its own.
        #[arg(long)]
        beside: Option<String>,
        /// Its first prompt: the brief. Not empty, and not starting with a dash.
        prompt: String,
    },
    /// Close what a handle names: a worker's tab with every split in it, or one split. A
    /// handle the terminal has nothing by (closed already, or mistyped) is no failure, and
    /// says so.
    Close {
        /// The handle tower worker start printed.
        handle: String,
    },
}

/// `folder` as a clean absolute path in words, for a worker to start in: it must be there.
/// A relative one is joined to this process's working directory as the system names it (on
/// macOS with its links resolved, so under `/private/var` for a folder in `/var`). Then
/// each `.` part is dropped and each `..` takes the part before it, by the words alone, as
/// a shell's `cd` and `pwd` do: no link in what the caller wrote is resolved.
fn worker_dir(folder: &Path) -> Result<String> {
    use std::path::Component;
    let given = std::path::absolute(folder)
        .with_context(|| format!("cannot make {} an absolute path", folder.display()))?;
    let mut dir = PathBuf::new();
    for part in given.components() {
        match part {
            Component::CurDir => {}
            // Above the root is the root.
            Component::ParentDir => {
                dir.pop();
            }
            part => dir.push(part),
        }
    }
    if !dir.is_dir() {
        bail!("{} is not a folder: nothing was started", dir.display());
    }
    (dir.to_str().map(String::from))
        .with_context(|| format!("the folder {} is not UTF-8", dir.display()))
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("tower: {e:#}");
            ExitCode::FAILURE
        }
    }
}

/// "Catalogue Lead (session cat-lead, colour blue)".
fn describe(lead: &Lead) -> String {
    let colour = lead.colour.map_or("unknown", Colour::name);
    format!("{} (session {}, colour {colour})", lead.name, lead.session)
}

/// "in progress, 1/5 tasks done (20%)".
fn progress(m: &Milestone) -> String {
    format!(
        "{}, {}/{} tasks done ({}%)",
        m.stage().label(),
        m.done_tasks(),
        m.tasks.len(),
        m.percent()
    )
}

/// "#12 is in progress, 3/5 subtasks done".
fn subtask_progress(t: &Task) -> String {
    format!(
        "{} is {}, {}/{} subtasks done",
        t.id,
        t.stage.label(),
        t.done_subtasks(),
        t.subtasks.len()
    )
}

/// "  label  value", the value's later lines indented under its first.
fn field(out: &mut String, label: &str, value: &str) {
    for (i, line) in value.lines().enumerate() {
        let label = if i == 0 { label } else { "" };
        out.push_str(&format!("  {label:<11}{line}\n"));
    }
}

fn or_none(value: &Option<String>) -> &str {
    value.as_deref().unwrap_or("none")
}

/// What `milestone set` and `task set` print: "set the details of M1", and, when it was
/// given a repo, where it is now, its lead there and the threads that went with it.
fn set_line(what: &str, moved: Option<&Moved>) -> String {
    let Some(moved) = moved else {
        return format!("set the details of {what}");
    };
    let lead =
        (moved.lead.as_ref()).map_or("no lead yet".to_string(), |l| format!("led by {}", l.name));
    format!(
        "set the details of {what}; it is in {}, {lead}, and its {} thread(s) are on {}'s board",
        moved.repo, moved.threads, moved.repo
    )
}

/// The repo a board waiter (`tower lead wait`) for `of` listens on.
/// Refuses a repo with no lead, and one not on the board, whose lock file, left by its last
/// listener, goes first.
fn listener_repo(path: &Path, of: RepoOf) -> Result<RepoId> {
    let mut store = Store::open(path)?;
    let found = store.lead(of);
    if let (Err(_), RepoOf::Repo(r)) = (&found, of)
        && !store.has_repo(r)?
    {
        control_tower::listen::forget_stream(path, r)?;
    }
    Ok(found?.1)
}

/// The home repo of the lead asking, for `tower lead <command>` with no repo: the lead whose
/// attached Claude session is this one (CLAUDE_CODE_SESSION_ID), as a join's is. Refuses a
/// shell outside Claude Code and a session no lead attached, naming the form with a repo.
fn asking_lead(store: &mut Store, command: &str) -> Result<RepoId> {
    let one = format!("to name one repo: tower lead {command} R<n>");
    let session = std::env::var("CLAUDE_CODE_SESSION_ID")
        .ok()
        .filter(|v| !v.is_empty())
        .with_context(|| {
            format!(
                "CLAUDE_CODE_SESSION_ID is not set: tower lead {command} with no repo covers \
                 every repo the lead leads, and is run from the lead's own attached Claude \
                 session (its Bash); {one}"
            )
        })?;
    store.lead_of_session(&session)?.with_context(|| {
        format!(
            "the Claude session {session} is no lead's: attach it first with tower lead attach \
             R<n>, then tower lead {command}; {one}"
        )
    })
}

/// What `tower lead attach` says: who is attached, and the board waiter that brings it its
/// posts. A lead of one repo is told the waiter of that repo, as it always was; a lead of
/// several (`repos`: its home repo, then the repos it joined) is told the one with no repo,
/// which covers them all, never the waiter of the one repo the command named: armed beside
/// the other, that one would stop it and leave the lead listening to one board.
fn attached_line(name: &str, session: &str, repo: RepoId, repos: &[RepoId]) -> String {
    let (boards, wait) = match repos {
        [] | [_] => (
            format!("the board of {repo}"),
            format!("tower lead wait {repo}"),
        ),
        _ => {
            let listed: Vec<String> = repos.iter().map(|r| r.to_string()).collect();
            let (last, rest) = listed.split_last().expect("several repos");
            (
                format!("the boards of {} and {last}", rest.join(", ")),
                "tower lead wait, with no repo, which covers every repo it leads".to_string(),
            )
        }
    };
    format!(
        "attached {name} as Claude session {session}; posts on {boards} reach it through its \
         board waiter ({wait}) and its Stop hook"
    )
}

/// What `tower repo remove` says it removed: "removed R5: its lead Old Lead (session
/// old-lead), 1 thread, 2 messages, 0 inbox items".
fn removed_line(repo: RepoId, r: &Removed) -> String {
    let lead = (r.lead.as_ref()).map_or("no lead".to_string(), |l| {
        format!("its lead {} (session {})", l.name, l.session)
    });
    let n = |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
    format!(
        "removed {repo}: {lead}, {}, {}, {}",
        n(r.threads, "thread", "threads"),
        n(r.messages, "message", "messages"),
        n(r.inbox, "inbox item", "inbox items")
    )
}

/// What `tower task remove` removed: "removed #4 Spike: 2 subtasks, 1 criterion, 1 thread,
/// 3 messages, 0 inbox items".
fn task_removed_line(task: TaskId, r: &TaskRemoved) -> String {
    let n = |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
    format!(
        "removed {task} {}: {}, {}, {}, {}, {}",
        r.title,
        n(r.subtasks, "subtask", "subtasks"),
        n(r.criteria, "criterion", "criteria"),
        n(r.threads, "thread", "threads"),
        n(r.messages, "message", "messages"),
        n(r.inbox, "inbox item", "inbox items")
    )
}

/// One line of `tower repo list`: "R1 /path, lead Catalogue (session cat-lead), M1 M2 #4", its
/// milestones then its standalone tasks.
fn repo_line(r: &RepoDetails) -> String {
    let path = r.path.as_deref().unwrap_or("(path not set)");
    let lead = (r.lead.as_ref()).map_or("no lead".to_string(), |l| {
        format!("lead {} (session {})", l.name, l.session)
    });
    let items: Vec<String> = (r.milestones.iter().map(|(m, _)| m.to_string()))
        .chain(r.standalone.iter().map(|(t, _, _)| t.to_string()))
        .collect();
    let items = if items.is_empty() {
        "no milestones or standalone tasks".to_string()
    } else {
        items.join(" ")
    };
    format!("{} {path}, {lead}, {items}", r.id)
}

/// A task's ticket in a listing, from its tracker link, so a lead matches the forge's
/// numbers to tasks without the title carrying them: "ticket #64", "ticket !19", the link
/// itself for another tracker, or "no ticket".
fn ticket(link: Option<&str>) -> String {
    match link.map(|l| (l, Ticket::of(l))) {
        Some((link, Ticket::Link)) => format!("ticket {link}"),
        Some((_, k)) => format!("ticket {k}"),
        None => "no ticket".into(),
    }
}

/// `tower repo show`: the repo, its lead, milestones, standalone tasks and threads, the
/// threads in the dashboard's order.
fn show_repo(r: &RepoDetails) -> String {
    let mut out = format!("{}\n", r.id);
    let path = r
        .path
        .as_deref()
        .unwrap_or("not set (tower repo set --path)");
    field(&mut out, "path", path);
    field(&mut out, "forge", or_none(&r.link));
    let lead = r.lead.as_ref().map(describe);
    field(&mut out, "lead", lead.as_deref().unwrap_or("none yet"));
    out.push_str("milestones\n");
    if r.milestones.is_empty() {
        out.push_str("  none\n");
    }
    for (id, title) in &r.milestones {
        out.push_str(&format!("  {id} {title}\n"));
    }
    out.push_str("standalone tasks\n");
    if r.standalone.is_empty() {
        out.push_str("  none\n");
    }
    for (id, title, link) in &r.standalone {
        out.push_str(&format!("  {id} {title} ({})\n", ticket(link.as_deref())));
    }
    threads(&mut out, ordered_threads(&r.threads, None), true);
    out
}

/// `tower milestone show`: the milestone, its details, its tasks and its threads, one per
/// line, the threads in the dashboard's order.
fn show_milestone(m: &Milestone, session: Option<&str>) -> String {
    let mut out = format!("{} {}\n", m.id, m.title);
    field(&mut out, "goal", &m.goal);
    field(&mut out, "stage", &progress(m));
    let repo = m.repo.map_or_else(
        || format!("none yet (tower milestone set {} --repo R<n>)", m.id),
        |r| r.to_string(),
    );
    field(&mut out, "repo", &repo);
    let lead = m.lead.as_ref().map(describe);
    field(&mut out, "lead", lead.as_deref().unwrap_or("none yet"));
    if m.lead.is_some() {
        let attached = session.map_or("not attached (tower lead attach)".into(), |s| {
            format!("attached, Claude session {s}")
        });
        field(&mut out, "session", &attached);
    }
    field(&mut out, "context", or_none(&m.details.context));
    field(&mut out, "spec", or_none(&m.details.spec));
    field(&mut out, "tracker", or_none(&m.details.link));
    out.push_str("tasks\n");
    if m.tasks.is_empty() {
        out.push_str("  none yet\n");
    }
    for t in &m.tasks {
        let who = t.details.assignee.as_deref().unwrap_or("unassigned");
        let blocked = (t.details.blocked.as_deref())
            .map(|r| format!(", blocked: {r}"))
            .unwrap_or_default();
        out.push_str(&format!(
            "  {} {} ({}, {who}{blocked}, {})\n",
            t.id,
            t.title,
            t.stage.label(),
            ticket(t.details.link.as_deref())
        ));
    }
    threads(&mut out, m.ordered_threads(None), true);
    out
}

/// `tower task show`: the task, its details, criteria, what it is blocked by, subtasks and
/// the threads linked to it, in the dashboard's order, from `board`, its repo's board.
fn show_task(t: &Task, milestone: Option<&Milestone>, board: &[Thread]) -> String {
    let d = &t.details;
    let mut out = format!("{} {}\n", t.id, t.title);
    field(&mut out, "stage", t.stage.label());
    field(&mut out, "blocked", d.blocked.as_deref().unwrap_or("no"));
    let under = milestone.map(|m| format!("{} {}", m.id, m.title));
    field(
        &mut out,
        "milestone",
        under.as_deref().unwrap_or("none (standalone)"),
    );
    if milestone.is_none() {
        let repo = d.repo.map_or_else(
            || format!("none yet (tower task set {} --repo R<n>)", t.id.0),
            |r| r.to_string(),
        );
        field(&mut out, "repo", &repo);
    }
    field(
        &mut out,
        "assignee",
        d.assignee.as_deref().unwrap_or("unassigned"),
    );
    field(
        &mut out,
        "doing",
        d.doing
            .as_ref()
            .map_or("nothing posted yet", |post| post.text.as_str()),
    );
    let by: Vec<String> = d.blocked_by.iter().map(TaskId::to_string).collect();
    let by = if by.is_empty() {
        "nothing".to_string()
    } else {
        by.join(", ")
    };
    field(&mut out, "blocked by", &by);
    field(&mut out, "MR", or_none(&d.mr));
    field(&mut out, "context", or_none(&d.context));
    field(&mut out, "tracker", or_none(&d.link));
    out.push_str("description\n");
    for line in or_none(&d.description).lines() {
        out.push_str(&format!("  {line}\n"));
    }
    out.push_str("acceptance criteria\n");
    if d.criteria.is_empty() {
        out.push_str("  none\n");
    }
    for (i, c) in d.criteria.iter().enumerate() {
        let mark = if c.done { "[x]" } else { "[ ]" };
        out.push_str(&format!("  {}. {mark} {}\n", i + 1, c.text));
    }
    out.push_str("subtasks\n");
    if t.subtasks.is_empty() {
        out.push_str("  none\n");
    }
    for s in &t.subtasks {
        out.push_str(&format!("  {} {} ({})\n", s.id, s.title, s.stage.label()));
    }
    threads(&mut out, ordered_threads(board, Some(t.id)), false);
    out
}

/// A show's "threads" section, one `thread_line` each, or "none".
fn threads(out: &mut String, threads: Vec<&Thread>, about: bool) {
    out.push_str("threads\n");
    if threads.is_empty() {
        out.push_str("  none\n");
    }
    for th in threads {
        out.push_str(&format!("  {}\n", thread_line(th, about)));
    }
}

/// "T3 Task #2 team (open, by cat-lead, 1 reply)", with `about` naming its task, if any:
/// "(open, about #2, by cat-lead, 1 reply)".
fn thread_line(th: &Thread, about: bool) -> String {
    let task = (th.task.filter(|_| about))
        .map(|t| format!(", about {t}"))
        .unwrap_or_default();
    format!(
        "{} {} ({}{task}, by {}, {})",
        th.id,
        th.title,
        th.status().name(),
        th.by,
        replies(th)
    )
}

/// `tower thread show`: the thread whole, `t` with every message, its linked task's title
/// if known, on `board` (its repo, and the milestone it is about if any); times are ages
/// at `now`.
fn show_thread(t: &Thread, board: &str, task_title: Option<&str>, now: i64) -> String {
    let mut out = format!("{} {}\n", t.id, t.title);
    let status = match &t.resolved {
        None => "open".to_string(),
        Some(r) => format!("resolved by {}, {}", r.by, ago(r.at, now)),
    };
    field(&mut out, "status", &status);
    let task = t.task.map(|id| match task_title {
        Some(title) => format!("{id} {title}"),
        None => id.to_string(),
    });
    field(&mut out, "task", task.as_deref().unwrap_or("none"));
    field(&mut out, "board", board);
    field(&mut out, "started by", &t.by);
    out.push_str("messages\n");
    for msg in &t.messages {
        out.push_str(&format!("  {}  {}\n", msg.author, ago(msg.at, now)));
        for line in msg.text.lines() {
            let indent = if line.is_empty() { "" } else { "    " };
            out.push_str(&format!("{indent}{line}\n"));
        }
    }
    out
}

/// "1 reply", "3 replies".
fn replies(t: &Thread) -> String {
    match t.replies() {
        1 => "1 reply".into(),
        n => format!("{n} replies"),
    }
}

/// `tower lead hook`, the plugin's Stop, StopFailure and SessionStart hooks, by the input's
/// `hook_event_name`. It runs before the board's path is read, so a SessionStart can keep
/// every failure quiet: a hook can never stop a session from starting, so what went
/// wrong, from an unset HOME to `claude` failing, goes to stderr (Claude Code's debug log),
/// nothing is printed and it exits 0. Of input it cannot read, only stdin failing to read
/// at all is quiet whatever the event (the event cannot be known then); bytes that are not
/// UTF-8 are read lossily, and input that is not JSON, or JSON naming no `hook_event_name`,
/// takes the Stop path, which refuses it with an error as it always has.
///
/// In tower's own relay (`relay::ENV` set) it does nothing at all, before reading anything:
/// a relay is never attached as a lead, has no turn counted and is told of no posts,
/// whatever a lead is named.
fn lead_hook() -> Result<()> {
    if std::env::var_os(control_tower::terminal::relay::ENV).is_some_and(|v| !v.is_empty()) {
        return Ok(());
    }
    let mut input = Vec::new();
    if let Err(e) = std::io::stdin().read_to_end(&mut input) {
        eprintln!("tower lead hook: cannot read the hook's input: {e}");
        return Ok(());
    }
    let input = String::from_utf8_lossy(&input).into_owned();
    let event = serde_json::from_str::<serde_json::Value>(&input)
        .ok()
        .and_then(|v| v["hook_event_name"].as_str().map(String::from));
    if event.as_deref() == Some("SessionStart") {
        let started = (|| {
            let path = board_path()?;
            let claude = control_tower::register::claude_path();
            let stop = std::sync::atomic::AtomicBool::new(false);
            // Each ask bounded, so all `session_start`'s asks fit the hook's own limit.
            let agents = || {
                control_tower::register::claude_within(
                    &claude,
                    &path,
                    &stop,
                    &["agents", "--json"],
                    control_tower::listen::LISTED_ASK,
                )
            };
            let outside = control_tower::terminal::outside_from_env(&path);
            // Claude Code gives a plugin's hooks its install folder, where the lead skill is.
            let skill = std::env::var_os("CLAUDE_PLUGIN_ROOT")
                .filter(|root| !root.is_empty())
                .map(|root| PathBuf::from(root).join("skills/lead/SKILL.md"));
            control_tower::listen::session_start(
                &path,
                &input,
                outside.as_deref(),
                skill.as_deref(),
                agents,
            )
        })();
        match started {
            Ok(Some(reply)) => println!("{reply}"),
            Ok(None) => {}
            Err(e) => eprintln!("tower lead hook (SessionStart): {e:#}"),
        }
        return Ok(());
    }
    // A turn ended on an API error: counted, never told (Claude Code ignores this output).
    if event.as_deref() == Some("StopFailure") {
        return control_tower::listen::turn_failed(&board_path()?, &input);
    }
    if let Some(reply) = control_tower::listen::hook(&board_path()?, &input)? {
        println!("{reply}");
    }
    Ok(())
}

/// The file beside the board `board` that the dashboard's key keeps the place it was last
/// pressed in outside the dashboard: the board's name with `.space-back` in place of its
/// extension.
fn back_path(board: &Path) -> PathBuf {
    board.with_extension("space-back")
}

/// The dashboard's command for the key to open, one word per argument: this tower's `ui` on
/// the board `board`, in the popup's mode when `popup`.
fn dashboard_command(board: &Path, popup: bool) -> Result<Vec<String>> {
    let exe = std::env::current_exe().context("cannot find this tower's own path")?;
    let word = |p: &Path, what: &str| {
        (p.to_str().map(String::from))
            .with_context(|| format!("{what} {} is not UTF-8", p.display()))
    };
    let mut command = vec!["env".to_string()];
    if popup {
        command.push(format!("{}=popup", control_tower::ui::MODE_VAR));
    }
    command.push(format!("TOWER_DB={}", word(board, "the board's path")?));
    command.extend([word(&exe, "tower's own path")?, "ui".into()]);
    Ok(command)
}

fn run(cli: Cli) -> Result<()> {
    if matches!(cli.command, Command::Lead(LeadCommand::Hook)) {
        return lead_hook();
    }
    let path = board_path()?;
    match cli.command {
        Command::Repo(RepoCommand::Add {
            path: checkout,
            link,
        }) => {
            let id = Store::open(&path)?.add_repo(&checkout, link.as_deref())?;
            println!("{id}");
            eprintln!("added repo {id}");
        }
        Command::Repo(RepoCommand::Set {
            repo,
            path: checkout,
            link,
        }) => {
            Store::open(&path)?.set_repo(repo, checkout.as_deref(), link.as_deref())?;
            println!("set the details of {repo}");
        }
        Command::Repo(RepoCommand::List) => {
            let mut store = Store::open(&path)?;
            let repos = store.repos()?;
            if repos.is_empty() {
                println!("no repos yet: add one with tower repo add <main checkout>");
            }
            for r in &repos {
                println!("{}", repo_line(r));
            }
            let (milestones, tasks) = store.without_repo()?;
            let ids: Vec<String> = (milestones.iter().map(ToString::to_string))
                .chain(tasks.iter().map(ToString::to_string))
                .collect();
            if !ids.is_empty() {
                println!(
                    "no repo yet: {}; give each one with tower milestone set M<n> --repo R<n> \
                     or tower task set <n> --repo R<n>",
                    ids.join(", ")
                );
            }
        }
        Command::Repo(RepoCommand::Show { repo }) => {
            print!("{}", show_repo(&Store::open(&path)?.repo(repo)?));
        }
        Command::Repo(RepoCommand::Remove { repo }) => {
            let mut store = Store::open(&path)?;
            let removed = store.remove_repo(repo);
            if let Ok(r) = &removed {
                println!("{}", removed_line(repo, r));
            }
            // Gone (now or before): its stream lock goes, unless a stream holds it, which
            // deletes it itself when it sees the repo gone.
            if !store.has_repo(repo)? {
                control_tower::listen::forget_stream(&path, repo).with_context(|| {
                    format!("{repo} is not on the board, but its stream lock is")
                })?;
            }
            removed?;
        }
        Command::Milestone(MilestoneCommand::Add { title, goal, repo }) => {
            let id = Store::open(&path)?.add_milestone(&title, &goal, repo)?;
            println!("{id}");
            let into = repo.map(|r| format!(" in {r}")).unwrap_or_default();
            eprintln!("added milestone {id}{into}");
        }
        Command::Milestone(MilestoneCommand::Done { milestone }) => {
            Store::open(&path)?.mark_milestone_done(milestone)?;
            println!("{milestone} is done");
        }
        Command::Milestone(MilestoneCommand::Set {
            milestone,
            title,
            goal,
            context,
            spec,
            link,
            repo,
        }) => {
            let fields = MilestoneFields {
                title: title.as_deref(),
                goal: goal.as_deref(),
                context: context.as_deref(),
                spec: spec.as_deref(),
                link: link.as_deref(),
                repo,
            };
            let moved = Store::open(&path)?.set_milestone(milestone, fields)?;
            println!("{}", set_line(&milestone.to_string(), moved.as_ref()));
        }
        Command::Milestone(MilestoneCommand::Show { milestone }) => {
            let mut store = Store::open(&path)?;
            let board = store.load()?;
            let m = (board.milestones.iter())
                .find(|m| m.id == milestone)
                .with_context(|| format!("there is no milestone {milestone} on the board"))?;
            let leads = store.attached_leads()?;
            let attached = (leads.iter()).find(|l| Some(l.repo) == m.repo);
            print!(
                "{}",
                show_milestone(m, attached.and_then(|l| l.claude_session.as_deref()))
            );
        }
        Command::Task(TaskCommand::Set {
            task,
            description,
            context,
            link,
            mr,
            assignee,
            repo,
        }) => {
            let fields = TaskFields {
                description: description.as_deref(),
                context: context.as_deref(),
                link: link.as_deref(),
                mr: mr.as_deref(),
                assignee: assignee.as_deref(),
                repo,
            };
            let moved = Store::open(&path)?.set_task(task, fields)?;
            println!("{}", set_line(&format!("task {task}"), moved.as_ref()));
        }
        Command::Task(TaskCommand::Show { task }) => {
            let mut store = Store::open(&path)?;
            let t = store.task(task)?;
            let board = store.load()?;
            let m = (board.milestones.iter()).find(|m| m.tasks.iter().any(|x| x.id == task));
            // Its threads are on its repo's board: its milestone's repo, or its own when
            // standalone, whatever milestones that repo has.
            let repo = m.map_or(t.details.repo, |m| m.repo);
            let threads = (repo.and_then(|r| board.repo(r))).map_or(&[][..], |r| &r.threads);
            print!("{}", show_task(&t, m, threads));
        }
        Command::Task(TaskCommand::Criterion(CriterionCommand::Add { task, text })) => {
            let n = Store::open(&path)?.add_criterion(task, &text)?;
            println!("{n}");
            eprintln!("added criterion {n} to task {task}");
        }
        Command::Task(TaskCommand::Criterion(CriterionCommand::Check { task, number })) => {
            let text = Store::open(&path)?.check_criterion(task, number, true)?;
            println!("criterion {number} of task {task} is met: {text}");
        }
        Command::Task(TaskCommand::Criterion(CriterionCommand::Uncheck { task, number })) => {
            let text = Store::open(&path)?.check_criterion(task, number, false)?;
            println!("criterion {number} of task {task} is not met: {text}");
        }
        Command::Task(TaskCommand::Criterion(CriterionCommand::Remove { task, number })) => {
            let text = Store::open(&path)?.remove_criterion(task, number)?;
            println!(
                "removed criterion {number} of task {task}: {text}; \
                 the criteria after it move up a number"
            );
        }
        Command::Task(TaskCommand::Unassign { task }) => {
            Store::open(&path)?.unassign(task)?;
            println!("task {task} is unassigned");
        }
        Command::Task(TaskCommand::Remove { task }) => {
            let removed = Store::open(&path)?.remove_task(task)?;
            println!("{}", task_removed_line(task, &removed));
        }
        Command::Task(TaskCommand::Block { task, reason }) => {
            let was = Store::open(&path)?.block_task(task, &reason)?;
            let was = was.map(|r| format!(" (was: {r})")).unwrap_or_default();
            println!(
                "task {task} is blocked: {}{was}; moving it to done clears it",
                reason.trim()
            );
        }
        Command::Task(TaskCommand::Unblock { task }) => {
            let was = Store::open(&path)?.unblock_task(task)?;
            println!("task {task} is no longer blocked (was: {was})");
        }
        Command::Task(TaskCommand::BlockedBy(BlockedByCommand::Add { task, other })) => {
            Store::open(&path)?.add_blocker(task, other)?;
            println!("task {task} is blocked by {other}");
        }
        Command::Task(TaskCommand::BlockedBy(BlockedByCommand::Remove { task, other })) => {
            Store::open(&path)?.remove_blocker(task, other)?;
            println!("task {task} is no longer blocked by {other}");
        }
        Command::Lead(LeadCommand::Add {
            repo,
            name,
            session,
            colour,
        }) => {
            let (lead, repo) = Store::open(&path)?.add_lead(repo, &name, &session, colour)?;
            println!("added lead {} for {repo}", describe(&lead));
        }
        Command::Lead(LeadCommand::Set {
            repo,
            name,
            session,
            colour,
        }) => {
            let mut store = Store::open(&path)?;
            let (lead, repo) = store.set_lead(repo, name.as_deref(), session.as_deref(), colour)?;
            // It changed on every repo it leads: its home repo first, whichever was named.
            let repos = store.lead_repos(RepoOf::Repo(repo))?;
            let repo = repos.home;
            let joined: Vec<String> = (repos.joined.iter()).map(|j| j.repo.to_string()).collect();
            let also = if joined.is_empty() {
                String::new()
            } else {
                format!(", and of {} it joined,", joined.join(", "))
            };
            println!("lead of {repo}{also} is now {}", describe(&lead));
        }
        Command::Lead(LeadCommand::Join {
            repo,
            milestones,
            said,
        }) => {
            let session = std::env::var("CLAUDE_CODE_SESSION_ID")
                .ok()
                .filter(|v| !v.is_empty());
            let mut store = Store::open(&path)?;
            let (lead, thread) =
                store.join_lead(session.as_deref(), repo, &milestones, said.as_deref())?;
            let home = store.lead_repos(RepoOf::Repo(repo))?.home;
            // A waiter of every repo takes the new lock at its next look; one for the home
            // repo alone never does, and the lead arms the one that covers both.
            let waiter = if control_tower::listen::picked_up(&path, home, repo)? {
                format!("its board waiter covers {repo} now, with no re-arm")
            } else {
                format!(
                    "no board waiter covers {repo}: arm tower lead wait, with no repo, run \
                     with Bash run_in_background, which covers every repo {} leads",
                    lead.name
                )
            };
            println!(
                "{} joined {repo}, beside its home repo {home}; the owner's words are on the \
                 board of {repo} in {thread}; {waiter}",
                lead.name
            );
        }
        Command::Lead(LeadCommand::Leave { repo }) => {
            let session = std::env::var("CLAUDE_CODE_SESSION_ID")
                .ok()
                .filter(|v| !v.is_empty());
            let (lead, thread) = Store::open(&path)?.leave_lead(session.as_deref(), repo)?;
            control_tower::listen::forget_stream(&path, repo)?;
            println!(
                "{} left {repo}; the owner is told in {thread}, and {repo} has no lead until \
                 one starts there (tower lead add {repo}) or joins it",
                lead.name
            );
        }
        Command::Lead(LeadCommand::Remove { repo }) => {
            let mut store = Store::open(&path)?;
            let (lead, repo) = store.lead(repo)?;
            // A listener holds the lock only while it runs, in a session that leads the repo.
            if control_tower::listen::listening(&path, repo)? {
                bail!(
                    "{} is listening: a board waiter for {repo} runs, so a session still leads \
                     it; close that session (or stop its waiter) first, then tower lead \
                     remove {repo}",
                    lead.name
                );
            }
            let evidence = format!(
                "{} was taken off {repo} with tower lead remove: nobody leads it now.",
                lead.name
            );
            let (lead, resolved) = store.remove_lead(repo, &evidence)?;
            control_tower::listen::forget_stream(&path, repo)?;
            let resolved = resolved
                .map(|t| format!("; resolved {t}, its \"Lead not listening\" thread"))
                .unwrap_or_default();
            println!(
                "removed the lead of {repo}, {}; its milestones, tasks and threads stay for \
                 the next lead (tower lead add {repo}){resolved}",
                describe(&lead)
            );
        }
        Command::Lead(LeadCommand::Attach { repo }) => {
            let session = std::env::var("CLAUDE_CODE_SESSION_ID")
                .ok()
                .filter(|v| !v.is_empty())
                .context(
                    "CLAUDE_CODE_SESSION_ID is not set: run tower lead attach from the lead's own \
                     Claude session (its Bash)",
                )?;
            let mut store = Store::open(&path)?;
            // Only the lead's own session attaches: Claude Code says who is asking.
            let (lead, repo) = store.lead(repo)?;
            let stop = std::sync::atomic::AtomicBool::new(false);
            let claude = control_tower::register::claude_path();
            let json =
                control_tower::register::claude(&claude, &path, &stop, &["agents", "--json"])
                    .context("cannot ask claude who is asking, so the session is not attached")?;
            check_asker(&json, &session, &lead, repo)?;
            let lead = store.attach_lead(repo, &session)?;
            let repos = store.lead_repos(RepoOf::Repo(repo))?.repos();
            println!("{}", attached_line(&lead.name, &session, repo, &repos));
            if let Some(notice) = control_tower::board::rename_notice(&lead, repo) {
                println!("{notice}");
            }
            if let Some(notice) = control_tower::terminal::outside_from_env(&path) {
                println!("{notice}");
            }
        }
        Command::Lead(LeadCommand::Wait { repo: Some(repo) }) => {
            let repo = listener_repo(&path, repo)?;
            control_tower::listen::wait(&path, Cover::Repo(repo))?;
        }
        Command::Lead(LeadCommand::Wait { repo: None }) => {
            let home = asking_lead(&mut Store::open(&path)?, "wait")?;
            control_tower::listen::wait(&path, Cover::Lead(home))?;
        }
        Command::Lead(LeadCommand::Unread { repo: Some(repo) }) => {
            let mut store = Store::open(&path)?;
            let repo = store.lead(repo)?.1;
            control_tower::listen::unread(&mut store, &path, repo, &mut std::io::stdout())?;
        }
        Command::Lead(LeadCommand::Unread { repo: None }) => {
            let mut store = Store::open(&path)?;
            let home = asking_lead(&mut store, "unread")?;
            control_tower::listen::unread_all(&mut store, &path, home, &mut std::io::stdout())?;
        }
        // Answered by `lead_hook` before the board's path is read.
        Command::Lead(LeadCommand::Hook) => unreachable!("tower lead hook runs before this"),
        Command::Task(TaskCommand::Add {
            title,
            milestone: Some(milestone),
            link,
            ..
        }) => {
            let id =
                Store::open(&path)?.insert_task(Some(milestone), None, &title, link.as_deref())?;
            println!("{id}");
            eprintln!("added task {id} under {milestone}");
        }
        Command::Task(TaskCommand::Add {
            title,
            milestone: None,
            repo,
            link,
        }) => {
            let id = Store::open(&path)?.insert_task(None, repo, &title, link.as_deref())?;
            println!("{id}");
            let into = repo.map(|r| format!(" in {r}")).unwrap_or_default();
            eprintln!("added standalone task {id}{into}");
        }
        Command::Task(TaskCommand::Hand { task, milestone }) => {
            let mut store = Store::open(&path)?;
            let lead = store.hand_task(task, milestone)?;
            let board = store.load()?;
            let m = (board.milestones.iter())
                .find(|m| m.id == milestone)
                .with_context(|| format!("{milestone} vanished after the task moved"))?;
            println!(
                "handed task {task} to {} on {milestone}; {milestone} is {}",
                lead.name,
                progress(m)
            );
        }
        Command::Task(TaskCommand::Stage { task, stage, by }) => {
            let mut store = Store::open(&path)?;
            let milestone = store.set_task_stage_by(task, stage, by.as_deref())?;
            let under = match milestone {
                None => match store.parent_of(task)? {
                    None => String::new(),
                    Some(parent) => format!("; {}", subtask_progress(&store.task(parent)?)),
                },
                Some(id) => {
                    let board = store.load()?;
                    let m = board
                        .milestones
                        .iter()
                        .find(|m| m.id == id)
                        .with_context(|| format!("{id} vanished after the task moved"))?;
                    format!("; {id} is {}", progress(m))
                }
            };
            println!("task {task} is {}{under}", stage.label());
        }
        Command::Subtask(SubtaskCommand::Add { title, task }) => {
            let mut store = Store::open(&path)?;
            let id = store.add_subtask(task, &title)?;
            println!("{id}");
            eprintln!(
                "added subtask {id} under {task}; {}",
                subtask_progress(&store.task(task)?)
            );
        }
        Command::Thread(ThreadCommand::New {
            board,
            by,
            task,
            title,
            message,
        }) => {
            refuse_owner(&by)?;
            let (id, repo) =
                Store::open(&path)?.open_thread(&board, &by, task, &title, &message)?;
            let about = match (task, &board) {
                (Some(t), _) => format!(" about {t}"),
                (None, BoardOf::Milestone(m)) => format!(" about {m}"),
                (None, BoardOf::Session(_)) => String::new(),
            };
            println!("{id}");
            eprintln!("opened thread {id} on the board of {repo}{about}");
        }
        Command::Thread(ThreadCommand::Resolve {
            thread,
            by,
            evidence,
        }) => {
            refuse_owner(&by)?;
            let t = Store::open(&path)?.resolve_thread(thread, &by, &evidence)?;
            println!("{thread} is resolved, {}", replies(&t));
        }
        Command::Thread(ThreadCommand::Show { thread }) => {
            let mut store = Store::open(&path)?;
            let t = store.thread(thread)?;
            let (repo, about) = store.thread_place(thread)?;
            let board = match about {
                Some(m) => {
                    let all = store.load()?;
                    let title = (all.milestones.iter())
                        .find(|x| x.id == m)
                        .with_context(|| format!("{m} vanished while {thread} was read"))?
                        .title
                        .clone();
                    format!("{repo}, about {m} {title}")
                }
                None => repo.to_string(),
            };
            let title = t
                .task
                .map(|id| store.task(id))
                .transpose()?
                .map(|x| x.title);
            let now = chrono::Utc::now().timestamp();
            print!("{}", show_thread(&t, &board, title.as_deref(), now));
        }
        Command::Post {
            thread,
            by,
            text,
            progress,
            handoff,
        } => {
            refuse_owner(&by)?;
            let text = if text == "-" {
                let mut read = String::new();
                std::io::stdin()
                    .read_to_string(&mut read)
                    .context("cannot read the message from stdin")?;
                read
            } else {
                text
            };
            let mut store = Store::open(&path)?;
            let (t, what) = if progress {
                (store.post_progress(thread, &by, &text)?, "progress ")
            } else if handoff {
                (store.post_handoff(thread, &by, &text)?, "hand-off ")
            } else {
                (store.post(thread, &by, &text)?, "")
            };
            println!("posted {what}to {thread}, {}", replies(&t));
        }
        Command::Worker(WorkerCommand::Start {
            name,
            dir,
            label,
            beside,
            prompt,
        }) => {
            // Each is one word to the terminal or to claude, which would read a leading
            // dash as a flag of its own.
            let words = [
                ("name", Some(&name)),
                ("label", label.as_ref()),
                ("brief", Some(&prompt)),
            ];
            for (what, word) in words {
                if let Some(word) = word.filter(|w| w.is_empty() || w.starts_with('-')) {
                    bail!("a worker's {what} is not empty and does not start with -: {word:?}");
                }
            }
            let dir = worker_dir(&dir)?;
            let command = ["claude", "-n", &name, &prompt].map(String::from);
            let beside = beside.map(terminal::Handle);
            let start = terminal::WorkerStart {
                label: label.as_deref().unwrap_or(&name),
                dir: &dir,
                command: &command,
                beside: beside.as_ref(),
            };
            let wait = (
                control_tower::worker::LISTED_WITHIN,
                control_tower::worker::ASK_EVERY,
            );
            let terminal = terminal::for_workers_from_env();
            let mut out = std::io::stdout();
            control_tower::worker::start(&*terminal, &path, &name, &start, wait, &mut out)?;
        }
        Command::Worker(WorkerCommand::Close { handle }) => {
            let terminal = terminal::for_workers_from_env();
            let handle = terminal::Handle(handle);
            println!(
                "{}",
                control_tower::worker::close(&*terminal, &path, &handle)?
            );
        }
        Command::Ui => control_tower::ui::run(&path)?,
        Command::Space { session, block } => {
            let here = Here { session, block };
            let terminal = terminal::module(terminal::exe_from_env());
            let dashboard = dashboard_command(&path, false)?;
            let Answer { shown, passed_over } =
                terminal.space(&path, &here, &back_path(&path), &dashboard)?;
            for why in passed_over {
                eprintln!("tower space: {why}");
            }
            match shown {
                Shown::Go(place) => println!("{}", serde_json::to_string(&place)?),
                Shown::Stay(why) => {
                    eprintln!("tower space: {why}");
                    println!("{{}}");
                }
            }
        }
        Command::Popup { session, block } => {
            let here = Here { session, block };
            let terminal = terminal::module(terminal::exe_from_env());
            terminal.popup(&path, &here, &dashboard_command(&path, true)?)?;
        }
        Command::Watch => control_tower::watch::run(&path)?,
        Command::Upgrade => {
            // Opening for writing runs any migrations, and refuses a newer board.
            Store::open(&path)?;
            println!(
                "board {} is at schema version {SCHEMA_VERSION}",
                path.display()
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use control_tower::board::{Message, Resolution};

    #[test]
    fn the_keys_dashboard_is_this_tower_on_this_board_in_its_mode() {
        let exe = std::env::current_exe().unwrap();
        let exe = exe.to_str().unwrap();
        let board = Path::new("/b/board.db");
        assert_eq!(
            dashboard_command(board, false).unwrap(),
            ["env", "TOWER_DB=/b/board.db", exe, "ui"]
        );
        assert_eq!(
            dashboard_command(board, true).unwrap(),
            [
                "env",
                "TOWER_UI_MODE=popup",
                "TOWER_DB=/b/board.db",
                exe,
                "ui"
            ]
        );
        assert_eq!(back_path(board), Path::new("/b/board.space-back"));
    }

    #[test]
    fn a_workers_folder_is_made_absolute_and_clean_by_its_words_with_no_link_resolved() {
        let dir = tempfile::tempdir().unwrap();
        let at = |p: &str| dir.path().join(p);
        std::fs::create_dir_all(at("shop.review/senior-1")).unwrap();
        std::fs::create_dir(at("shop")).unwrap();
        std::os::unix::fs::symlink(at("shop.review"), at("link")).unwrap();
        let clean = |p: PathBuf| worker_dir(&p).unwrap();
        let word = |p: &str| at(p).to_str().unwrap().to_string();
        // The skill's Stage 2 line, from the checkout: `..` takes the part before it.
        assert_eq!(
            clean(at("shop/../shop.review/senior-1")),
            word("shop.review/senior-1")
        );
        assert_eq!(clean(at("./shop/./../shop/.")), word("shop"));
        // A link is kept as written, and `..` after one goes by the words, not the link.
        assert_eq!(clean(at("link/senior-1")), word("link/senior-1"));
        assert_eq!(clean(at("link/../shop")), word("shop"));
        // Above the root is the root.
        assert_eq!(clean(PathBuf::from("/../../.")), "/");
        // The cleaned folder must be there.
        let gone = worker_dir(&at("shop/../nowhere")).unwrap_err().to_string();
        assert_eq!(
            gone,
            format!("{} is not a folder: nothing was started", word("nowhere"))
        );
    }

    /// #187: a routine wake ends the lead's turn with no text, in principle 12 and in its
    /// check, and nothing in the skill or the Stop hook's words still asks for a closing
    /// line; the skill has the lead mark its own forge activity for the forge waiter.
    #[test]
    fn the_lead_skill_ends_a_routine_wake_with_no_text_and_marks_its_own_forge_activity() {
        let skill = include_str!("../claude-plugin/skills/lead/SKILL.md");
        // One paragraph's words on one line, however it is wrapped.
        let flat = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
        let from = skill.find("\n12. **Quiet by default.**").unwrap();
        let to = from + skill[from..].find("\n## Starting\n").unwrap();
        let quiet = flat(&skill[from..to]);
        assert!(
            quiet.contains(
                "A routine wake, one that changes nothing for the owner (a waiter ending with \
                 nothing new, a duplicate notice, your own push, open or merge reported back, a \
                 plan or acknowledgement, a flag you handled), ends the turn with no text at all"
            ),
            "{quiet}"
        );
        assert!(
            quiet.ends_with(
                "Check: no message in the owner's pane says that nothing changed, and a \
                 routine wake leaves no message there."
            ),
            "{quiet}"
        );
        let all = flat(skill);
        assert!(all.contains(
            "Routine board traffic (a plan, an acknowledgement, a flag you handled) gets \
             nothing in the pane: end the turn with no text at all (principle 12)."
        ));
        for gone in ["one short line", "draws a nudge"] {
            assert!(!all.contains(gone), "the skill still says {gone:?}");
        }
        assert!(all.contains("it never ends your waiter and is not among your unread"));
        assert!(all.contains(r#"bash "${CLAUDE_SKILL_DIR}/forge-wait" --mine '#12' fix/12-sort"#));
        // A mark cannot tell the lead's change from someone else's before it: the lead reads.
        assert!(all.contains(
            "A mark hides everything on the item since the last poll, whoever did it, not only \
             what you did: the owner's comment on the PR a few minutes before your push is left \
             out with the push. So mark first, then read the item whole (`gh pr view 12 \
             --comments`, or the MR's notes) and act on what you find: a read from earlier in \
             the turn does not count, as what landed between it and the mark is hidden too."
        ));
    }

    /// #194's QA: a lead of several repos attaches first and then arms, so what attach says
    /// is the last thing it reads before arming: it names the waiter with no repo, never
    /// `tower lead wait R2`, which would stop the waiter of every repo. A lead of one repo
    /// is told what it always was.
    #[test]
    fn attach_names_the_waiter_of_every_repo_to_a_lead_of_several() {
        let (r1, r2, r3) = (RepoId(1), RepoId(2), RepoId(3));
        assert_eq!(
            attached_line("cat-lead", "sess-1", r1, &[r1]),
            "attached cat-lead as Claude session sess-1; posts on the board of R1 reach it \
             through its board waiter (tower lead wait R1) and its Stop hook"
        );
        // Whichever of its repos the command names.
        for named in [r1, r2] {
            assert_eq!(
                attached_line("cat-lead", "sess-1", named, &[r1, r2]),
                "attached cat-lead as Claude session sess-1; posts on the boards of R1 and R2 \
                 reach it through its board waiter (tower lead wait, with no repo, which \
                 covers every repo it leads) and its Stop hook"
            );
        }
        let three = attached_line("cat-lead", "sess-1", r3, &[r1, r2, r3]);
        assert!(
            three.contains("posts on the boards of R1, R2 and R3 reach it"),
            "{three}"
        );
        assert!(!three.contains("tower lead wait R"), "{three}");
    }

    /// #194, spec 3b: the skill teaches a lead to join a repo only on the owner's words,
    /// quoted; to attach and then arm the one waiter with no repo once it leads several; the
    /// rules of a joined repo; leaving; and to arm a waiter again once when it fails with a
    /// board error right after an upgrade. Each command it shows is one tower takes, and a
    /// lead of one repo keeps its order: arm, then attach.
    #[test]
    fn the_lead_skill_teaches_joining_on_the_owners_words_one_waiter_and_leaving() {
        let skill = include_str!("../claude-plugin/skills/lead/SKILL.md");
        let flat = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
        let all = flat(skill);
        let from = skill.find("\n## Joined repos\n").unwrap();
        let to = from + skill[from..].find("\n## External trackers\n").unwrap();
        let joined = flat(&skill[from..to]);
        let mark = format!("\"({})\"", control_tower::listen::OUTSIDE_PIECE);
        for taught in [
            "Join a repo only when the owner names it and the piece in their own words, in \
             this session or on the forge. Quote those words as they were said:",
            r#"tower lead join <R2> --milestone <M> --milestone <M> --said "<the owner's words>""#,
            "Never join on your own judgment, a worker's request or your reading of a ticket",
            "You do not triage or pick up the rest of its backlog, and you open no Backlog \
             order thread there.",
            // The mark as tower prints it, and what the lead does with such a post.
            mark.as_str(),
            "Pass it on with one post on that post's thread that mentions `@manager`",
            "name `<R2>` and quote the grant from its SDLC or standing context",
            "Your home repo's grant is no grant there",
            "`gh issue view 12 -R <owner>/<repo>`",
            r#"`git -C "$C2" status`"#,
            r#"cd "$C2" && bash "${CLAUDE_SKILL_DIR}/forge-wait" Handle"#,
            r#"cd "$C2" && bash "${CLAUDE_SKILL_DIR}/forge-wait" --mine '#12' fix/12-sort"#,
            r#"git -C "$C2" worktree add ../<repo>.worktrees/<#NN-slug> -b <branch> <default branch>"#,
            "tower lead leave <R2>",
            // What the board cannot say for the lead (Stage 2): a join's cursor starts at
            // the newest post, and a piece the owner ends early still has its open tasks.
            "Posts made on that board before you joined are not among your unread: read the \
             open threads of the piece's milestones (`tower milestone show <M>`) before any \
             work there.",
            "When the owner ends the piece before it is finished, what becomes of each open \
             task is the owner's to decide: ask once (principle 4), and never mark one Done \
             to get out.",
            "It is refused for your home repo, which you never leave.",
            "`tower lead set <R> --session \"<new name>\"` (or `--name`) changes you on every \
             repo you lead in one step",
        ] {
            assert!(joined.contains(taught), "Joined repos lacks: {taught}");
        }
        // Several repos: attach, then the forms with no repo. One repo: as it was.
        assert!(all.contains(
            "attach first, then arm. `tower lead attach <R>`, then `tower lead unread` and \
             `tower lead wait`, both with no repo, the waiter with `run_in_background`."
        ));
        let arm = all
            .find("1. Run `tower lead unread <R>`, then `tower lead wait <R>` with the Bash")
            .unwrap();
        let attach = all.find("2. `tower lead attach <R>`. It checks").unwrap();
        assert!(arm < attach);
        // The waiter of the old tower, still running across an upgrade (#191's QA).
        assert!(all.contains(
            "a waiter that fails with a board error right after a tower upgrade (it was \
             started by the old tower and cannot read the upgraded board, as in \"no such \
             column\") is armed again once, and reported only if the new one fails too."
        ));
        // Each form it teaches, as tower takes it.
        let parsed = |args: &[&str]| match Cli::try_parse_from(args).unwrap().command {
            Command::Lead(l) => l,
            _ => panic!("{args:?} is not a lead command"),
        };
        let join = [
            "tower",
            "lead",
            "join",
            "R2",
            "--milestone",
            "M4",
            "--milestone",
            "M5",
            "--said",
            "lead the checkout piece too",
        ];
        let LeadCommand::Join {
            repo,
            milestones,
            said,
        } = parsed(&join)
        else {
            panic!("not a join");
        };
        let milestones: Vec<String> = milestones.iter().map(|m| m.to_string()).collect();
        assert_eq!(repo.to_string(), "R2");
        assert_eq!(milestones, ["M4", "M5"]);
        assert_eq!(said.as_deref(), Some("lead the checkout piece too"));
        assert!(matches!(
            parsed(&["tower", "lead", "wait"]),
            LeadCommand::Wait { repo: None }
        ));
        assert!(matches!(
            parsed(&["tower", "lead", "unread"]),
            LeadCommand::Unread { repo: None }
        ));
        let LeadCommand::Leave { repo } = parsed(&["tower", "lead", "leave", "R2"]) else {
            panic!("not a leave");
        };
        assert_eq!(repo.to_string(), "R2");
    }

    #[test]
    fn the_lead_skills_workers_steps_start_and_close_through_tower_never_rex() {
        let skill = include_str!("../claude-plugin/skills/lead/SKILL.md");
        let from = skill.find("\n## Workers\n").unwrap();
        let to = from + skill[from..].find("\n## The message board\n").unwrap();
        let workers = &skill[from..to];
        // Each rex command a text names, by its first three words, on one line or wrapped
        // over two: `rex` and then any whitespace.
        let rex_commands = |text: &str| -> Vec<String> {
            (text.match_indices("rex"))
                .filter(|(at, rex)| text[at + rex.len()..].starts_with(char::is_whitespace))
                .map(|(at, _)| {
                    let words: Vec<&str> = text[at..].split_whitespace().take(3).collect();
                    words.join(" ")
                })
                .collect()
        };
        assert_eq!(
            rex_commands("close it: `rex\n    window close <id>`, or `rex split -b <b>`"),
            ["rex window close", "rex split -b"]
        );
        // No step runs rex: the only one named is the one a worker must never run.
        let named: Vec<String> = (rex_commands(workers).into_iter())
            .filter(|command| !command.starts_with("rex session rename"))
            .collect();
        assert_eq!(named, [] as [String; 0]);
        // Each start it shows, and the close, as tower takes them.
        for shown in [
            "tower worker start <name> --dir \"$w\" --label \"<#NN slug>\" \"<brief>\"",
            "tower worker start <name> --dir <the worktree's absolute path> \\\n          \
             --beside <the implementer's handle> \"<brief>\"",
            "tower worker start <name> --dir ../<repo>.review/<name> \\\n          \
             --beside <the implementer's handle> \"<brief>\"",
            "tower worker start <name> --dir ../<repo>.standing/<name> \"<brief>\"",
            "`tower worker close <its handle>`",
        ] {
            assert!(
                workers.contains(shown),
                "the skill no longer shows: {shown}"
            );
        }
        let parsed = |args: &[&str]| match Cli::try_parse_from(args).unwrap().command {
            Command::Worker(w) => w,
            _ => panic!("{args:?} is not a worker command"),
        };
        let tab = [
            "tower", "worker", "start", "dev-1", "--dir", "/w", "--label", "#1 x", "Brief",
        ];
        let WorkerCommand::Start {
            name,
            dir,
            label,
            beside,
            prompt,
        } = parsed(&tab)
        else {
            panic!("not a start");
        };
        assert_eq!((name.as_str(), prompt.as_str()), ("dev-1", "Brief"));
        assert_eq!(
            (dir.as_path(), label.as_deref()),
            (Path::new("/w"), Some("#1 x"))
        );
        assert_eq!(beside, None);
        let split = [
            "tower", "worker", "start", "qa-1", "--dir", "/w", "--beside", "h,1", "Test",
        ];
        let WorkerCommand::Start { label, beside, .. } = parsed(&split) else {
            panic!("not a start");
        };
        assert_eq!((label, beside.as_deref()), (None, Some("h,1")));
        let WorkerCommand::Close { handle } = parsed(&["tower", "worker", "close", "h,1"]) else {
            panic!("not a close");
        };
        assert_eq!(handle, "h,1");
    }

    #[test]
    fn the_rex_snippet_runs_the_keys_commands_as_tower_parses_them_and_brew_fills_it_in() {
        let snippet = include_str!("../rex/control-tower.lua");
        // Both actions run `tower <command> --session <s> --block <b>`, which tower takes.
        let argv = r#"{ tower, command, "--session", ctx.session_id, "--block", ctx.block_id }"#;
        assert!(snippet.contains(argv));
        for command in ["space", "popup"] {
            assert!(snippet.contains(&format!("run(\"{command}\", ctx)")));
            let args = [
                "tower",
                command,
                "--session",
                "session:a",
                "--block",
                "block:1",
            ];
            let (Command::Space { session, block } | Command::Popup { session, block }) =
                Cli::try_parse_from(args).unwrap().command
            else {
                panic!("tower {command} is not the key's command");
            };
            assert_eq!((session.as_str(), block.as_str()), ("session:a", "block:1"));
        }
        // brew writes its prefix over the snippet's placeholder, checks it did, and the
        // release puts the snippet in the archive brew installs from.
        assert!(snippet.contains(r#"local prefix = "@HOMEBREW_PREFIX@""#));
        let formula = include_str!("../packaging/control-tower.rb.in");
        assert!(formula.contains(
            r#"inreplace pkgshare/"rex/control-tower.lua", "@HOMEBREW_PREFIX@", HOMEBREW_PREFIX.to_s"#
        ));
        assert!(
            formula.contains(r##"assert_match "local prefix = \"#{HOMEBREW_PREFIX}\"", snippet"##)
        );
        assert!(formula.contains(r#"refute_match "@HOMEBREW_PREFIX@", snippet"#));
        let release = include_str!("../.github/workflows/release.yml");
        assert!(release.contains("cp -R rex stage/"));
        assert!(release.contains(r#"tar -czf "$ARCHIVE" -C stage tower claude rex"#));
    }

    fn message(id: i64, author: &str, text: &str, at: i64) -> Message {
        Message {
            id,
            author: author.into(),
            text: text.into(),
            at,
        }
    }

    #[test]
    fn a_thread_shows_whole_oldest_first_with_ages_at_now() {
        let now = 1_000_000;
        let t = Thread::whole(
            ThreadId(3),
            "Task #2 team".into(),
            Some(TaskId(2)),
            Some(Resolution {
                by: "senior".into(),
                at: now - 120,
            }),
            vec![
                message(1, "cat-lead", "Opening it.", now - 2 * 86_400 - 5),
                message(2, "dev-2", "Plan:\n1. layout\n\n2. tests", now - 3 * 3600),
                message(3, "qa", "all green", now - 59),
                message(4, "senior", "approved", now - 120),
            ],
        );
        assert_eq!(
            show_thread(&t, "R1", Some("New book shelf"), now),
            "T3 Task #2 team
  status     resolved by senior, 2m ago
  task       #2 New book shelf
  board      R1
  started by cat-lead
messages
  cat-lead  2d ago
    Opening it.
  dev-2  3h ago
    Plan:
    1. layout

    2. tests
  qa  now
    all green
  senior  2m ago
    approved
"
        );
    }

    #[test]
    fn an_open_thread_with_no_task_or_a_task_gone_from_the_board_says_so() {
        let open = |task| {
            Thread::whole(
                ThreadId(4),
                "Chat".into(),
                task,
                None,
                vec![message(1, "qa", "hi", 10)],
            )
        };
        let shown = show_thread(&open(None), "R1, about M1 MVP", None, 10);
        assert!(
            shown.starts_with(
                "T4 Chat\n  status     open\n  task       none\n  board      R1, about M1 MVP\n"
            ),
            "{shown}"
        );
        // A linked task with no title given shows by its id alone.
        let shown = show_thread(&open(Some(TaskId(9))), "R1", None, 10);
        assert!(shown.contains("\n  task       #9\n"), "{shown}");
    }

    #[test]
    fn a_thread_line_names_its_task_only_when_asked_and_only_if_it_has_one() {
        let t = |id, task| {
            Thread::whole(
                ThreadId(id),
                "Team".into(),
                task,
                None,
                vec![
                    message(1, "cat-lead", "go", 0),
                    message(2, "dev-2", "copy", 1),
                ],
            )
        };
        assert_eq!(
            thread_line(&t(3, Some(TaskId(2))), true),
            "T3 Team (open, about #2, by cat-lead, 1 reply)"
        );
        assert_eq!(
            thread_line(&t(3, Some(TaskId(2))), false),
            "T3 Team (open, by cat-lead, 1 reply)"
        );
        assert_eq!(
            thread_line(&t(5, None), true),
            "T5 Team (open, by cat-lead, 1 reply)"
        );
    }
}
