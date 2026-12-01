//! Live delivery: every post reaches who it is for while they work, run by `tower
//! watch` on its own thread every `DELIVER_EVERY`. The one path for posts from the CLI, the
//! watch and the dashboard alike: the board keeps a cursor, the last message id every
//! recipient has been offered, and how far each recipient was sent beyond it, recorded
//! before each send (`Store::mark_sent`), so a post reaches each recipient at most once.
//! A round starts sends to workers within `WORKER_BUDGET` and checks for a stop before each
//! send; a send it starts has its whole limit (`terminal::SEND_TIMEOUT`), so none is cut
//! short. What it did not get to (out of time, stopped, the terminal not answering its agent
//! list) stays after the cursor and goes next round, so a stalled terminal never holds a
//! stop or an upgrade for long and loses nothing. The terminal is reached only through the
//! terminal module (`terminal`): its agents, and its prompt to one by name, whose trace
//! (the relay's: who, the text, exit, duration, cost, answer) is logged before
//! how the send went.
//!
//! Who gets a post (`plan`): never a lead, who hears of its board's posts through its own
//! board waiter and Stop hook (`listen`), but:
//! - Each worker a post @mentions (`board::mentioned`), and the task's assignee when the
//!   lead posts in the thread of a task not done (a done task's worker has finished,
//!   and the lead closes it, often seconds after its sign-off; a post meant for it @mentions
//!   it), through the terminal's prompt to an agent its agent list shows by that name
//!   (ignoring case), the text stripped of control characters first (`sanitise`). Never
//!   the author, a lead or the owner, and never for a `system` post: the watch prompts
//!   workers itself.
//!
//! The posts for one recipient in one drain are one send, so a burst is one message and no
//! session's burst or repeat limits drop it.
//!
//! A lead of another board than the post's hears only its own board, so a post naming it
//! (its name or session, ignoring case) is sent to no one: it is a send to that lead
//! (`Recipient::Lead`) the round judges, never the terminal's, and tells its author on the
//! post's thread which board to post on (`OTHER_LEAD`), with no item for the owner (#145).
//! The post's own lead stays silent, as above, even when its session leads another board:
//! one lead on several boards is one recipient (spec 3b), so that reply never fires for a
//! post on any board the lead leads, and a post on someone else's board that names it is one
//! send to it, by its home board, whichever of its boards comes first.
//!
//! A name no agent in the terminal has and no worker on the board ever had (no task's assignee, no
//! post's author: `Pending::known`) is someone the post only seemed to name, like `@name` or
//! `@media` quoted without backticks, or a worker's name misspelt. Its failure is
//! no item for the owner: tower replies on the post's thread to its author instead
//! (`UNKNOWN_NAME`), and that reply goes to the author like any post, once. When that reply
//! cannot reach its author (closed since its post, say), the failure is only logged: no
//! item for the owner, no reply to a reply.
//!
//! Any other send that fails (a worker at a prompt, a worker the board knew that the
//! terminal no longer has while it can still need the posts (below), a relay that sent
//! nothing) opens a failure episode for its recipient, which posts one `@manager` item for
//! the owner's awareness (`Store::delivery_failed`); while it is open further failures are
//! only logged, and a send that gets through ends it; one open longer than `EPISODE_EXPIRES`
//! is told again. The item is a `system` post, so it goes to no worker: it cannot start a
//! storm. A round's item is per board, but the recipients it could not reach because the
//! relay's own run ended on the same error (`Prompted::cause`: a provider outage, which
//! stops every send at once) are one item for that error, naming each on every board. An
//! item goes in the thread of the first recipient it names (#146). A send that may have
//! arrived (stopped at its limit, no answer) is logged only, never resent and no item. A
//! send that went to someone else (`Sent::Misrouted`) always posts its own item naming who
//! got it, open episode or not (`Store::misrouted`), tower's replies too: it is worse than
//! a lost send.
//!
//! A worker the board knew that the terminal no longer has is the owner's item only while it
//! can still need the posts: it is the assignee of a task not done, or a post in the send is
//! less than `CATCH_UP` old. Otherwise it is a closed worker, and the posts are ones a watch
//! catching up after a stop found (#128): logged only, no episode and no item. A send to an
//! agent the terminal lists goes whatever the post's age.
//!
//! A send to a name the terminal has no agent by waits first, while its oldest post is under
//! `START_GRACE` old: a lead posts a worker's brief, then starts it, and the terminal lists
//! it a few seconds later (#133). It is marked sent to no one, so it stays after the cursor,
//! held for that name alone (every other recipient's sends go, recorded beyond the cursor),
//! and goes the round the terminal lists the name. Only past the grace is it any of the
//! failures above. A send made only of tower's replies is not held: they go to a post's
//! author, who had started.
//!
//! A name no worker has had that is all a mention reads of a lead's name or session, one from
//! before #184 that a post cannot mention whole (`@Some` for "Some Lead"), is that lead cut
//! short: on the post's own board the reply says so (`CUT_SHORT`), that the post reached the
//! lead anyway and what to mention it by; another board's lead is told of as above.
//!
//! A post's author is told of every name in it no worker has had in one reply (#135): a send
//! to such a name, past its grace, is judged one post at a time, each once it is
//! `START_GRACE` old, and the posts from the first under that wait. So every such name in a
//! post is judged in the same round, a grace and up to a round after the post, whatever is
//! posted after it, and a worker listed after an older post to it was judged still gets the
//! newer ones. A send to another board's lead is judged the same way, so the one reply
//! names it too.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::board::{
    DELIVERY_FAILURE, Lead, MAX_MESSAGE_CHARS, OWNER_AUTHOR, RepoId, SYSTEM_AUTHOR, TaskId,
    ThreadId, closed_worker_hint, hidden, is_mention, mentioned,
};
use crate::store::Store;
use crate::terminal::{Listed, Sent, Terminal};

/// How often the watch delivers what was posted since it last did.
pub const DELIVER_EVERY: Duration = Duration::from_secs(5);
/// The most characters one send to a worker carries; the rest is named, not typed.
pub const WORKER_CAP: usize = 8000;
/// How long one round may go on starting sends to workers; the rest goes next round. A send
/// started has its own limit (`terminal::SEND_TIMEOUT`), so a round can run that much past
/// this, and none is cut short.
pub const WORKER_BUDGET: Duration = Duration::from_secs(10);
/// How long a failure episode stays told: a recipient still failing after this is told
/// again, with a new item.
pub const EPISODE_EXPIRES: i64 = 60 * 60;
/// How old the newest post in a send to a worker the terminal no longer has may be, in
/// seconds, for its failure to be the owner's item when the worker is no task's assignee:
/// an older one is a closed worker's, found by a watch catching up, and is logged only.
pub const CATCH_UP: i64 = 60 * 60;
/// How long a send to a name the terminal has no agent by waits, in seconds from its oldest
/// post, before it is a failure: a worker is often started just after its brief is posted,
/// and is listed a few seconds later (#133).
pub const START_GRACE: i64 = 60;
/// The most characters of a failure's reason a failure item quotes.
pub(crate) const WHY_CHARS: usize = 300;
/// How tower's reply to a post's author starts after "@<author> ", when the post named
/// someone no worker on the board is: the reply goes to that author, and only to it.
pub const UNKNOWN_NAME: &str = "no worker is named ";
/// How tower's reply to a post's author starts after "@<author> " when the post named the
/// lead of another board, who hears only its own board (#145): the reply goes to that
/// author, and only to it.
pub const OTHER_LEAD: &str = "a lead hears only its own board, so your post did not reach ";
/// How tower's reply to a post's author starts after "@<author> " when the post's mention
/// was only the start of the name of its own board's lead, a name from before #184 that a
/// post cannot mention whole: the reply goes to that author, and only to it.
pub const CUT_SHORT: &str = "a mention reads only part of the name of ";
/// The most names one such reply lists.
const UNKNOWN_NAMES_MAX: usize = 10;

/// A post to deliver, with where it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Post {
    pub id: i64,
    pub thread: ThreadId,
    /// The repo whose board it is on.
    pub repo: RepoId,
    /// The task its thread is linked to, if any.
    pub task: Option<TaskId>,
    pub author: String,
    pub text: String,
    /// When it was posted, in seconds since the epoch.
    pub posted_at: i64,
    /// Read as a lead's unread post (`Store::tell_lead`): whether it is outside the lead's
    /// piece, on a repo the lead joined (spec 3b). Never set on a post to deliver.
    pub outside: bool,
}

/// A lead's board: its repo and its lead, with the lead's home repo. A lead of several
/// repos has one for each, all with the same home.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeadBoard {
    pub repo: RepoId,
    /// The lead's home repo: `repo` itself, or the repo it started on when it joined `repo`.
    pub home: RepoId,
    pub lead: Lead,
}

impl LeadBoard {
    fn is_lead(&self, name: &str) -> bool {
        name.eq_ignore_ascii_case(&self.lead.session) || name.eq_ignore_ascii_case(&self.lead.name)
    }

    /// This lead's name, else its session, that `name` (ignoring case) is all a mention
    /// reads of, one a post cannot mention whole: "Some Lead" for `@Some` (#184).
    fn cut_of(&self, name: &str) -> Option<&str> {
        [&self.lead.name, &self.lead.session]
            .into_iter()
            .find(|full| {
                !is_mention(full)
                    && (mentioned(&format!("@{full}")).first())
                        .is_some_and(|read| read.eq_ignore_ascii_case(name))
            })
            .map(String::as_str)
    }

    /// Whether `name` is this lead's name or session cut short (`cut_of`).
    fn cut_short(&self, name: &str) -> bool {
        self.cut_of(name).is_some()
    }
}

/// What one drain delivers: the posts after the cursor, every lead's board, the tasks not
/// done with their assignees by repo, and how far each recipient (`Recipient::key`) was
/// sent beyond the cursor already.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Pending {
    pub posts: Vec<Post>,
    pub leads: Vec<LeadBoard>,
    /// Each task not done that has an assignee: its id, its repo (`None` for a task in no
    /// repo) and its assignee.
    pub open: Vec<(TaskId, Option<RepoId>, String)>,
    pub sent: HashMap<String, i64>,
    /// Every name a worker has had on the board, lower case: each task's assignee and each
    /// author of a post but tower and the owner, never a lead taken off the board.
    pub known: HashSet<String>,
}

impl Pending {
    /// The assignee of `task` while it is not done: who a lead's post in its thread goes to.
    fn assignee(&self, task: TaskId) -> Option<&str> {
        (self.open.iter())
            .find(|(t, _, _)| *t == task)
            .map(|(_, _, a)| a.as_str())
    }

    /// Whether a worker on the board was ever named `name`, ignoring case.
    fn knows(&self, name: &str) -> bool {
        self.known.contains(&name.to_ascii_lowercase())
    }

    /// Whether the worker `name` (ignoring case) is the assignee of a task not done, on any
    /// board.
    fn assigns(&self, name: &str) -> bool {
        (self.open.iter()).any(|(_, _, a)| a.eq_ignore_ascii_case(name))
    }

    /// The tasks on `repo`'s board, not done and in id order, whose assignee is the worker
    /// `name` (ignoring case): the ones a failure to reach it there says how to clear.
    fn assigned_to(&self, name: &str, repo: RepoId) -> Vec<TaskId> {
        let mut tasks: Vec<TaskId> = (self.open.iter())
            .filter(|(_, r, a)| *r == Some(repo) && a.eq_ignore_ascii_case(name))
            .map(|(t, _, _)| *t)
            .collect();
        tasks.sort_by_key(|t| t.0);
        tasks
    }
}

/// Who a send is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recipient {
    /// A worker, by its name in lower case: names are compared ignoring case.
    Worker(String),
    /// The lead of another board than the post's: never sent anything, since a lead hears
    /// only its own board; the post's author is told where to post instead (#145).
    Lead(LeadBoard),
}

impl Recipient {
    /// Its key in the board's failure episodes and sends: a worker's name ignoring case, or
    /// "lead R<n>" for another board's lead, which no worker's name can be (it has a space).
    pub fn key(&self) -> String {
        match self {
            Recipient::Worker(name) => name.to_ascii_lowercase(),
            Recipient::Lead(board) => format!("lead {}", board.repo),
        }
    }
}

/// One send: a recipient and the posts for it, as indexes into `Pending::posts`, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Batch {
    pub to: Recipient,
    pub posts: Vec<usize>,
}

/// Who each pending post goes to, as one batch per worker, in the order a post first
/// named them, and one per lead of another board a post named, whose author is told where
/// to post instead (#145). A recipient is not sent a post it was sent already
/// (`Pending::sent`).
pub fn plan(pending: &Pending) -> Vec<Batch> {
    let mut workers: Vec<Batch> = Vec::new();
    for (i, post) in pending.posts.iter().enumerate() {
        let Some(board) = pending.leads.iter().find(|l| l.repo == post.repo) else {
            continue;
        };
        // Tower's own posts reach no worker, but its reply to an author reaches that one, and
        // never a lead, so a reply never draws one.
        let reply = post.author.eq_ignore_ascii_case(SYSTEM_AUTHOR);
        let mut names: Vec<&str> = if reply {
            match replied_to(&post.text) {
                Some(author) => vec![author],
                None => continue,
            }
        } else {
            mentioned(&post.text)
        };
        if board.is_lead(&post.author)
            && let Some(assignee) = post.task.and_then(|t| pending.assignee(t))
        {
            names.push(assignee);
        }
        let mut named: Vec<Recipient> = Vec::new();
        for name in names {
            // A name must start with a letter or digit, so no post puts an option ("@--help")
            // in a terminal's arguments.
            let skip = !name.starts_with(|c: char| c.is_ascii_alphanumeric())
                || name.eq_ignore_ascii_case(&post.author)
                || name.eq_ignore_ascii_case(OWNER_AUTHOR)
                || name.eq_ignore_ascii_case(SYSTEM_AUTHOR)
                || board.is_lead(name);
            // Names are compared ignoring case: `@Senior` is senior. Another board's lead
            // hears only its own board, so its mention is told to the author (#145).
            // One lead on several boards is one recipient, by its home board, where a thread
            // opened by its session name goes (spec 3b).
            let lead = (pending.leads.iter()).find(|l| l.is_lead(name) && l.repo == l.home);
            let to = match lead {
                Some(_) if skip || reply => continue,
                Some(other) => Recipient::Lead(other.clone()),
                None if skip => continue,
                None => Recipient::Worker(name.to_ascii_lowercase()),
            };
            if !named.contains(&to) {
                named.push(to);
            }
        }
        for to in named {
            match workers.iter_mut().find(|b| b.to == to) {
                Some(b) => b.posts.push(i),
                None => workers.push(Batch { to, posts: vec![i] }),
            }
        }
    }
    for b in &mut workers {
        let done = pending.sent.get(&b.to.key()).copied().unwrap_or(i64::MIN);
        b.posts.retain(|&i| pending.posts[i].id > done);
    }
    workers.retain(|b| !b.posts.is_empty());
    workers
}

/// The author tower's reply `text` is for, when it is one (`UNKNOWN_NAME`, `CUT_SHORT`,
/// `OTHER_LEAD`).
fn replied_to(text: &str) -> Option<&str> {
    let (to, rest) = text.strip_prefix('@')?.split_once(' ')?;
    [UNKNOWN_NAME, CUT_SHORT, OTHER_LEAD]
        .iter()
        .any(|start| rest.starts_with(start))
        .then_some(to)
}

/// What a post's author is told in tower's one reply to it (#135): the names in it no
/// worker on the board has had, the names that are only the start of its own board's
/// lead's (#184), and the other boards' leads it named (#145), a name cut short too.
#[derive(Debug)]
struct Told {
    /// The post, as an index into `Pending::posts`.
    post: usize,
    names: Vec<String>,
    /// Each name cut short of the post's own board's lead, with that lead's board.
    cut: Vec<(String, LeadBoard)>,
    leads: Vec<LeadBoard>,
}

/// The entry for `post` in a round's replies, added when it has none.
fn told(list: &mut Vec<Told>, post: usize) -> &mut Told {
    let at = match list.iter().position(|t| t.post == post) {
        Some(at) => at,
        None => {
            list.push(Told {
                post,
                names: Vec::new(),
                cut: Vec::new(),
                leads: Vec::new(),
            });
            list.len() - 1
        }
    };
    &mut list[at]
}

/// `items` as "a", "a or b", "a, b or c".
fn or_list(items: &[String]) -> String {
    match items {
        [one] => one.clone(),
        [init @ .., last] => format!("{} or {last}", init.join(", ")),
        [] => String::new(),
    }
}

/// How tower's reply addresses `author`: with a mention when the author's name is one (a
/// lead's name with spaces is not; its board waiter brings it the reply anyway).
fn addressed(author: &str) -> String {
    if is_mention(author) {
        format!("@{author}")
    } else {
        format!("{author}:")
    }
}

/// Tower's one reply to `author` for a post: of the names in it no worker on the board has
/// had (`unknown_text`), then of the names cut short of its own board's lead (`cut_text`),
/// then of the other boards' leads it named (`lead_text`).
fn reply_text(author: &str, told: &Told, terminal: &str) -> String {
    let mut text = match told.names.as_slice() {
        [] => addressed(author),
        names => unknown_text(author, names, terminal),
    };
    // Each part starts with "a": a capital after a sentence, none after the address.
    let mut sentence = !told.names.is_empty();
    for part in [cut_text(&told.cut), lead_text(&told.leads)] {
        match part.strip_prefix('a') {
            Some(rest) if sentence => {
                text.push_str(" A");
                text.push_str(rest);
            }
            Some(_) => {
                text.push(' ');
                text.push_str(&part);
            }
            None => continue,
        }
        sentence = true;
    }
    text
}

/// What tower's reply says of `cut`, the names in a post that are only the start of the
/// name of its own board's lead, starting with `CUT_SHORT`: the name that was cut (the
/// lead's name, or its session, said to be the lead's), that the post reached the lead
/// anyway (a lead reads its whole board), and what to mention it by: its session, else its
/// name, whichever a post can mention whole. Empty for none. A post's board has one lead,
/// so the first entry's lead is every entry's.
fn cut_text(cut: &[(String, LeadBoard)]) -> String {
    let Some((first, board)) = cut.first() else {
        return String::new();
    };
    let lead = &board.lead;
    let names: Vec<String> = cut.iter().map(|(n, _)| format!("`@{n}`")).collect();
    let whose = match board.cut_of(first) {
        Some(full) if full != lead.name => {
            format!("`{full}`, the session of `{}`, the lead", lead.name)
        }
        _ => format!("`{}`, the lead", lead.name),
    };
    let handle = [&lead.session, &lead.name]
        .into_iter()
        .find(|n| is_mention(n));
    let mention = match handle {
        Some(handle) => format!("Mention it as `@{handle}`."),
        None => "It cannot be mentioned until it is renamed.".to_string(),
    };
    format!(
        "{CUT_SHORT}{whose} of this board ({}), so {} named no one. Your post reached the lead \
         all the same: a lead reads every post on its own board. {mention}",
        board.repo,
        or_list(&names)
    )
}

/// Tower's reply to `author` for a post that named `names`, none of them a worker on the
/// board.
fn unknown_text(author: &str, names: &[String], terminal: &str) -> String {
    let mut quoted: Vec<String> = (names.iter().take(UNKNOWN_NAMES_MAX))
        .map(|n| format!("`@{n}`"))
        .collect();
    if names.len() > UNKNOWN_NAMES_MAX {
        quoted.push(format!("{} more", names.len() - UNKNOWN_NAMES_MAX));
    }
    format!(
        "{} {UNKNOWN_NAME}{}, so your post reached no one by that name: {terminal} has no \
         such agent and no worker on this board has had the name. If you meant a worker, check \
         the name; if you were quoting, put it in backticks.",
        addressed(author),
        or_list(&quoted)
    )
}

/// What tower's reply says of `leads`, the leads of other boards a post named, starting
/// with `OTHER_LEAD`: each lead, by its session (with `@` when that is a mention; a session
/// with a space is not), and the board to post on to reach it, with the command quoting a
/// session with a space so it can be typed as given. Empty for none.
fn lead_text(leads: &[LeadBoard]) -> String {
    let quoted: Vec<String> = (leads.iter().map(|l| &l.lead.session))
        .map(|s| {
            if is_mention(s) {
                format!("`@{s}`")
            } else {
                format!("`{s}`")
            }
        })
        .collect();
    let new = |l: &LeadBoard| {
        if l.lead.session.contains(char::is_whitespace) {
            format!("`tower thread new \"{}\"`", l.lead.session)
        } else {
            format!("`tower thread new {}`", l.lead.session)
        }
    };
    match leads {
        [] => String::new(),
        [one] => format!(
            "{OTHER_LEAD}{}: post on its board, {}, instead ({}, or `tower post` to a thread \
             there).",
            quoted[0],
            one.repo,
            new(one)
        ),
        _ => {
            let boards: Vec<String> = (leads.iter().zip(&quoted))
                .map(|(l, q)| format!("{} for {q} ({})", l.repo, new(l)))
                .collect();
            format!(
                "{OTHER_LEAD}{}: post on each one's board instead, {}, or `tower post` to a \
                 thread there.",
                or_list(&quoted),
                boards.join(", ")
            )
        }
    }
}

/// `text` as it is safe to hand on to a worker: every control character but newline dropped
/// (tab made a space), so no escape sequence reaches a terminal, and every character
/// `board::hidden` names (format, line and paragraph separators) dropped too.
pub fn sanitise(text: &str) -> String {
    text.chars()
        .filter_map(|c| match c {
            '\n' => Some('\n'),
            '\t' => Some(' '),
            c if hidden(&c) => None,
            c => Some(c),
        })
        .collect()
}

/// The text of one send: `head`, then each post as "[T3 #12] dev-2: text", as many as fit
/// in `cap` characters, then how many more there are and the threads they are in.
fn compose(head: &str, posts: &[&Post], cap: usize) -> String {
    let mut text = head.to_string();
    let mut chars = text.chars().count();
    for (i, p) in posts.iter().enumerate() {
        let about = p.task.map(|t| format!(" {t}")).unwrap_or_default();
        let one = format!("\n\n[{}{about}] {}: {}", p.thread, p.author, p.text);
        let rest = &posts[i..];
        let mut threads: Vec<String> = Vec::new();
        for t in rest.iter().map(|p| p.thread.to_string()) {
            if !threads.contains(&t) {
                threads.push(t);
            }
        }
        // Room is kept for the line saying how many more there are.
        let tail = format!(
            "\n\nand {} more on the board, in {} (tower thread show T<n>).",
            rest.len(),
            threads.join(", ")
        );
        let len = one.chars().count();
        if chars + len + tail.chars().count() > cap && i > 0 {
            text.push_str(&tail);
            return text;
        }
        text.push_str(&one);
        chars += len;
    }
    text
}

/// What a worker receives, sanitised: the posts for it, and how to answer.
pub fn worker_text(posts: &[&Post]) -> String {
    let n = posts.len();
    let s = if n == 1 { "" } else { "s" };
    let head = format!("control-tower: {n} post{s} for you; answer on the board with tower post.");
    sanitise(&compose(&head, posts, WORKER_CAP))
}

/// `claude agents --json`'s list (`json`), through the core's reader (`terminal::parse`).
fn sessions(json: &str) -> Result<Vec<Listed>> {
    crate::terminal::parse(json).map_err(anyhow::Error::msg)
}

/// Whether `claude agents --json`'s list (`json`) has the Claude session `session`: a
/// session it lists is running.
pub fn listed(json: &str, session: &str) -> Result<bool> {
    let sessions = sessions(json)?;
    Ok((sessions.iter()).any(|s| s.session_id.as_deref() == Some(session)))
}

/// Whether `claude agents --json`'s list (`json`) has a session named `name`, ignoring
/// case: a worker by that name is running.
pub fn named(json: &str, name: &str) -> Result<bool> {
    let sessions = sessions(json)?;
    Ok((sessions.iter()).any(|s| {
        s.name
            .as_deref()
            .is_some_and(|n| n.eq_ignore_ascii_case(name))
    }))
}

/// Checks that `session`, the Claude session asking to attach, is the lead `lead` (its
/// registered session name), by `claude agents --json`'s list (`json`): the session must
/// be listed under that name, ignoring case. So no other session can take the lead's
/// posts.
pub fn check_asker(json: &str, session: &str, lead: &Lead, repo: RepoId) -> Result<()> {
    let sessions = sessions(json)?;
    let Some(found) = (sessions.iter()).find(|s| s.session_id.as_deref() == Some(session)) else {
        anyhow::bail!(
            "claude agents --json lists no session {session}; run tower lead attach from the \
             lead's own Claude session"
        );
    };
    match found.name.as_deref() {
        Some(name) if name.eq_ignore_ascii_case(&lead.session) => Ok(()),
        name => anyhow::bail!(
            "this Claude session is named {}, not {}, the session the lead of {repo} \
             registered; only the lead attaches its session",
            name.map_or("nothing".into(), |n| format!("\"{n}\"")),
            format_args!("\"{}\"", lead.session)
        ),
    }
}

/// One recipient a drain could not reach, as the failure item names it: who and why, as
/// "dev-1: <why>", and how to clear it when it is gone from the terminal and the assignee of
/// `tasks` (not done, on the item's board).
fn failure_line(to: &Recipient, why: &str, tasks: &[TaskId]) -> String {
    let why: String = why.chars().take(WHY_CHARS).collect();
    let hint = match tasks {
        [] => String::new(),
        tasks => format!("; {}", closed_worker_hint(tasks)),
    };
    match to {
        Recipient::Worker(name) => format!("{name}: {why}{hint}"),
        Recipient::Lead(board) => format!("{}: {why}{hint}", board.lead.session),
    }
}

/// The one delivery failure item of a drain (for the owner's awareness, as it starts with
/// `DELIVERY_FAILURE`), naming the recipients whose failure episodes it
/// opened (`lines`), as many as fit in a board message.
fn failure_text(lines: &[&str]) -> String {
    if let [line] = lines {
        return format!("{DELIVERY_FAILURE}{line}. Its posts stay on the board.");
    }
    let head = format!(
        "{DELIVERY_FAILURE}{} recipients; their posts stay on the board:",
        lines.len()
    );
    listing(head, lines)
}

/// The one delivery failure item for the recipients one error stopped (`cause`, the relay's
/// own run ending on it), on every board, naming each (`names`, "dev-1 (R1)"): one item for
/// one cause (#146).
fn cause_text(cause: &str, names: &[&str]) -> String {
    let cause: String = cause.chars().take(WHY_CHARS).collect();
    let head = format!(
        "{DELIVERY_FAILURE}{} recipients, all on one error: the relay's run ended on \"{cause}\". \
         Their posts stay on the board:",
        names.len()
    );
    listing(head, names)
}

/// `head`, then a line per item of `lines`, as many as fit in a board message.
fn listing(mut text: String, lines: &[&str]) -> String {
    for (i, line) in lines.iter().enumerate() {
        let one = format!("\n- {line}");
        // Room for the last line; the watch log names every one.
        if text.chars().count() + one.chars().count() > MAX_MESSAGE_CHARS - 100 {
            text.push_str(&format!(
                "\n- and {} more, in the watch's log",
                lines.len() - i
            ));
            break;
        }
        text.push_str(&one);
    }
    text
}

/// A recipient a round could not reach, for its failure item.
struct Failure {
    /// The board of its first post, and that post's thread, where its item goes when it is
    /// the first the item names.
    board: RepoId,
    thread: ThreadId,
    /// Its failure episode's key (`Recipient::key`).
    key: String,
    /// What a board's item says of it (`failure_line`), and an item for one cause
    /// (`cause_text`): "dev-1 (R1)".
    line: String,
    named: String,
    /// Its log line.
    said: String,
    /// The error the send shares with every send it stopped (`Prompted::cause`), if any.
    cause: Option<String>,
}

/// The items for a round's `failed`, in order of their first failure, each its cause and
/// the failures (indexes) it names: the failures sharing a cause with another, on any
/// board, are one item for that cause (#146); the rest are one item per board.
fn items(failed: &[Failure]) -> Vec<(Option<&str>, Vec<usize>)> {
    let mut items: Vec<(Option<&str>, RepoId, Vec<usize>)> = Vec::new();
    for (i, f) in failed.iter().enumerate() {
        let cause = (f.cause.as_deref()).filter(|&c| {
            (failed.iter())
                .filter(|o| o.cause.as_deref() == Some(c))
                .count()
                > 1
        });
        let at = (items.iter()).position(|(c, b, _)| match cause {
            Some(_) => *c == cause,
            None => c.is_none() && *b == f.board,
        });
        match at {
            Some(at) => items[at].2.push(i),
            None => items.push((cause, f.board, vec![i])),
        }
    }
    items.into_iter().map(|(c, _, g)| (c, g)).collect()
}

/// The delivery side of the watch: the board it drains and the terminal it prompts through.
pub struct Deliver {
    db: PathBuf,
    terminal: Arc<dyn Terminal>,
    /// Set by SIGTERM or Ctrl-C: checked between drains.
    stop: Arc<AtomicBool>,
    /// Held through each drain, from taking the posts to the last send: the watch takes it
    /// before it restarts itself (an exec ends every thread), so an upgrade never drops
    /// posts already taken.
    gate: Arc<Mutex<()>>,
    /// How long a round may start sends to workers (`WORKER_BUDGET`; shorter in tests).
    budget: Duration,
    /// How long one send may take (`terminal::SEND_TIMEOUT`; shorter in tests).
    send_limit: Duration,
    /// Why the terminal's agent list last failed, said once until it answers or the reason
    /// changes.
    unread_said: Mutex<Option<String>>,
}

impl Deliver {
    pub fn new(db: &Path, terminal: Arc<dyn Terminal>, stop: Arc<AtomicBool>) -> Deliver {
        Deliver {
            db: db.to_path_buf(),
            terminal,
            stop,
            gate: Arc::default(),
            budget: WORKER_BUDGET,
            send_limit: crate::terminal::SEND_TIMEOUT,
            unread_said: Mutex::default(),
        }
    }

    /// The gate a drain holds: whoever holds it knows no drain is between taking posts
    /// and sending them.
    pub fn gate(&self) -> Arc<Mutex<()>> {
        Arc::clone(&self.gate)
    }

    /// Delivers every post since the last drain, at `now`, passing `log` a line per send,
    /// all with the gate held (from taking the posts to the last line logged), so a
    /// restart never execs mid-drain. Fails, sending nothing, when the board cannot be
    /// read; a single send or record that fails is logged and the rest still go.
    pub fn drain(&self, now: i64, log: &dyn Fn(&str)) -> Result<()> {
        // A drain that panicked left nothing half done on the board: carry on.
        let _held = self.gate.lock().unwrap_or_else(PoisonError::into_inner);
        self.send_round(now)?.iter().for_each(|l| log(l));
        Ok(())
    }

    /// One round of `drain`, its gate held: the lines to log.
    fn send_round(&self, now: i64) -> Result<Vec<String>> {
        // One terminal for the whole round: its list, its texts and its sends agree.
        let terminal = self.terminal.current();
        let mut store = Store::open(&self.db)?;
        let pending = store.take_pending()?;
        let mut log = Vec::new();
        let deadline = Instant::now() + self.budget;
        // The posts (indexes) of the sends this round held, each counted once: the cursor
        // stops before the first.
        let mut held: BTreeSet<usize> = BTreeSet::new();
        // The terminal's agent names, asked once, before the first worker send.
        let mut agents: Option<Result<Vec<String>, String>> = None;
        // The recipients not reached, in order, told in one item per board, or per cause
        // when several share one (`items`).
        let mut failed: Vec<Failure> = Vec::new();
        // What each post's author is told, in one reply per post.
        let mut tells: Vec<Told> = Vec::new();
        for mut batch in plan(&pending) {
            let mut posts: Vec<&Post> = batch.posts.iter().map(|&i| &pending.posts[i]).collect();
            let remaining = deadline.saturating_duration_since(Instant::now());
            let waits = self.stop.load(Ordering::Relaxed) || remaining.is_zero();
            if !waits && agents.is_none() {
                let timeout = remaining.min(crate::terminal::terminal_timeout());
                let listed = terminal.agents(&self.db, timeout);
                agents = Some(
                    (listed.map(|a| a.into_iter().map(|a| a.name).collect()))
                        .map_err(|e| e.to_string()),
                );
                self.say_unread(terminal.name(), agents.as_ref(), &mut log);
            }
            let unread = matches!(agents, Some(Err(_)));
            if waits || unread {
                held.extend(&batch.posts);
                continue;
            }
            let key = batch.to.key();
            if let Recipient::Lead(other) = &batch.to {
                // Never sent, and judged one post at a time once each is `START_GRACE` old,
                // as a name no worker has had is, so a post naming both gets one reply (#135).
                if let Some(at) = posts.iter().position(|p| now - p.posted_at < START_GRACE) {
                    let rest = batch.posts.split_off(at);
                    posts.truncate(at);
                    log.push(format!(
                        "{} post(s) naming {}, the lead of {}, wait until each is a grace old, \
                         so each author is told of every name in a post at once",
                        rest.len(),
                        other.lead.session,
                        other.repo
                    ));
                    held.extend(&rest);
                }
                let Some(last) = posts.last().map(|p| p.id) else {
                    continue;
                };
                let n = posts.len();
                match store.mark_sent(&key, last) {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(e) => {
                        log.push(format!("did not judge {n} post(s) naming {key}: {e:#}"));
                        held.extend(&batch.posts);
                        continue;
                    }
                }
                for &i in &batch.posts {
                    // Unless the post named it by a name cut short too (#184).
                    let tell = told(&mut tells, i);
                    if !tell.leads.contains(other) {
                        tell.leads.push(other.clone());
                    }
                }
                log.push(format!(
                    "{n} post(s) name {}, the lead of {}, who hears only its own board; no item \
                     for the owner",
                    other.lead.session, other.repo
                ));
                continue;
            }
            // Whether the terminal has an agent by the name: only one it has not can have
            // been closed, or be starting still.
            let listed = match &batch.to {
                Recipient::Worker(name) => matches!(&agents,
                    Some(Ok(a)) if a.iter().any(|a| a.eq_ignore_ascii_case(name))),
                Recipient::Lead(_) => unreachable!("judged above, never sent"),
            };
            // Tower's replies, each to the author of a post: one that had started.
            let replies = (posts.iter()).all(|p| p.author.eq_ignore_ascii_case(SYSTEM_AUTHOR));
            let oldest = posts.iter().map(|p| p.posted_at).min().unwrap_or(now);
            if !listed && !replies && now - oldest < START_GRACE {
                // A worker started just after its brief was posted (#133): nothing is marked
                // sent, so the send goes the round the terminal lists it, and is judged as
                // any other once its oldest post is `START_GRACE` old.
                log.push(format!(
                    "{} post(s) for {key} wait: {} has no agent named {key} yet; a worker may \
                     be starting",
                    posts.len(),
                    terminal.name()
                ));
                held.extend(&batch.posts);
                continue;
            }
            // A name no worker has had is judged one post at a time, each once it is
            // `START_GRACE` old (#135): the posts from the first under that wait. So every
            // such name in a post is judged in the same round, and its author gets one reply.
            if !listed
                && !replies
                && !pending.knows(&key)
                && let Some(at) = posts.iter().position(|p| now - p.posted_at < START_GRACE)
            {
                let rest = batch.posts.split_off(at);
                posts.truncate(at);
                log.push(format!(
                    "{} post(s) for {key} wait until each is a grace old, so each author is \
                     told of every name in a post at once",
                    rest.len()
                ));
                held.extend(&rest);
                if posts.is_empty() {
                    continue;
                }
            }
            let n = posts.len();
            let last = posts.last().map_or(0, |p| p.id);
            match store.mark_sent(&key, last) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(e) => {
                    log.push(format!("did not send {n} post(s) to {}: {e:#}", key));
                    held.extend(&batch.posts);
                    continue;
                }
            }
            let (who, sent, gone, cause) = match &batch.to {
                Recipient::Worker(name) => {
                    let (sent, cause) = if listed {
                        // A send that starts has its whole limit: the budget only stops the
                        // next one starting, so none is cut short and lost.
                        let text = worker_text(&posts);
                        let prompted = terminal.prompt(&self.db, name, &text, self.send_limit);
                        log.extend(prompted.trace);
                        (prompted.sent, prompted.cause)
                    } else {
                        let why = format!("{} has no agent named {name}", terminal.name());
                        (Sent::Failed(why), None)
                    };
                    (name.clone(), sent, !listed, cause)
                }
                Recipient::Lead(_) => unreachable!("judged above, never sent"),
            };
            log.push(match sent {
                Sent::Delivered => match store.delivered(&key) {
                    Ok(true) => format!("delivered {n} post(s) to {who}, reachable again"),
                    Ok(false) => format!("delivered {n} post(s) to {who}"),
                    Err(e) => format!("delivered {n} post(s) to {who}; failed to record it: {e:#}"),
                },
                Sent::Unsure(why) => {
                    format!("sent {n} post(s) to {who}, not confirmed ({why}); not resent")
                }
                // Sent to someone else, a reply of tower's too: always the owner's own item,
                // whatever failure episode is open for the recipient.
                Sent::Misrouted(why) => {
                    let said = format!("could not deliver {n} post(s) to {who}: {why}");
                    let text = failure_text(&[&failure_line(&batch.to, &why, &[])]);
                    match store.misrouted(posts[0].thread, now, &text) {
                        Ok(t) => format!("{said}; told the owner in {t}"),
                        Err(e) => format!("{said}; failed to tell the owner: {e:#}"),
                    }
                }
                // Tower's reply to an author that is gone by now (closed after its post):
                // advice no one else needs, so it is logged, never the owner's item.
                Sent::Failed(why) if replies => {
                    format!("could not deliver tower's reply to {who}: {why}; logged only")
                }
                Sent::Failed(why) if gone && !pending.knows(&who) => {
                    for &i in &batch.posts {
                        // The start of a lead's name that a post cannot mention whole
                        // (#184): the post's own board's lead first, then another board's,
                        // told as any other board's lead is (#145).
                        let own = pending.posts[i].repo;
                        let lead = (pending.leads.iter())
                            .filter(|l| l.cut_short(&who))
                            .min_by_key(|l| (l.repo != own, l.repo != l.home));
                        let tell = told(&mut tells, i);
                        match lead {
                            Some(l) if l.repo == own => tell.cut.push((who.clone(), l.clone())),
                            Some(l) if !tell.leads.contains(l) => tell.leads.push(l.clone()),
                            Some(_) => {}
                            None => tell.names.push(who.clone()),
                        }
                    }
                    format!(
                        "could not deliver {n} post(s) to {who}: {why}, a name no worker on \
                         the board has had; no item for the owner"
                    )
                }
                // A closed worker's posts, found by a watch catching up after a stop: no task
                // of its is open and none of the posts is recent, so no one needs them now.
                Sent::Failed(why)
                    if gone
                        && !pending.assigns(&who)
                        && posts.iter().all(|p| now - p.posted_at >= CATCH_UP) =>
                {
                    format!(
                        "could not deliver {n} post(s) to {who}: {why}, a worker with no task \
                         not done and no post to it in the last hour; no item for the owner"
                    )
                }
                Sent::Failed(why) => {
                    let (m, thread) = (posts[0].repo, posts[0].thread);
                    let tasks = if gone {
                        pending.assigned_to(&who, m)
                    } else {
                        Vec::new()
                    };
                    failed.push(Failure {
                        board: m,
                        thread,
                        line: failure_line(&batch.to, &why, &tasks),
                        named: format!("{who} ({m})"),
                        said: format!("could not deliver {n} post(s) to {who}: {why}"),
                        key,
                        cause,
                    });
                    continue;
                }
            });
        }
        let upto = match held.first() {
            Some(&i) => pending.posts[i].id - 1,
            None => pending.posts.last().map_or(0, |p| p.id),
        };
        if let Err(e) = store.advance_delivery(upto) {
            log.push(format!("could not move the delivery cursor: {e:#}"));
        }
        if !held.is_empty() {
            let n = held.len();
            log.push(format!("{n} post(s) wait for the next round"));
        }
        tells.sort_by_key(|t| t.post);
        for tell in &tells {
            let post = &pending.posts[tell.post];
            if post.author.eq_ignore_ascii_case(SYSTEM_AUTHOR) {
                log.push(format!(
                    "tower's post {} named no worker; not told",
                    post.id
                ));
                continue;
            }
            let text = reply_text(&post.author, tell, terminal.name());
            let what: Vec<&str> = [
                (!tell.names.is_empty()).then_some("the name(s) no worker has had"),
                (!tell.cut.is_empty()).then_some("its lead's name cut short"),
                (!tell.leads.is_empty()).then_some("the lead(s) of another board it named"),
            ]
            .into_iter()
            .flatten()
            .collect();
            let what = what.join(" and ");
            log.push(match store.tower_reply(post.thread, &text, now) {
                Ok(true) => format!("told {} in {} of {what}", post.author, post.thread),
                Ok(false) => format!(
                    "did not tell {} of {what}: {} is resolved",
                    post.author, post.thread
                ),
                Err(e) => format!("failed to tell {} in {}: {e:#}", post.author, post.thread),
            });
        }
        for (cause, group) in items(&failed) {
            let failed: Vec<&Failure> = group.iter().map(|&i| &failed[i]).collect();
            let keys: Vec<(&str, ThreadId)> = (failed.iter())
                .map(|f| (f.key.as_str(), f.thread))
                .collect();
            let text = |opened: &[usize]| match cause {
                Some(cause) if opened.len() > 1 => {
                    let names: Vec<&str> =
                        opened.iter().map(|&i| failed[i].named.as_str()).collect();
                    cause_text(cause, &names)
                }
                _ => {
                    let lines: Vec<&str> =
                        opened.iter().map(|&i| failed[i].line.as_str()).collect();
                    failure_text(&lines)
                }
            };
            match store.delivery_failed(&keys, now, text) {
                Ok(told) => {
                    for (i, f) in failed.iter().enumerate() {
                        let said = &f.said;
                        log.push(match &told {
                            Some((t, opened)) if opened.contains(&i) => {
                                format!("{said}; told the owner in {t}")
                            }
                            _ => format!("{said} (the owner was told already)"),
                        });
                    }
                }
                Err(e) => (failed.iter())
                    .for_each(|f| log.push(format!("{}; failed to tell the owner: {e:#}", f.said))),
            }
        }
        Ok(log)
    }

    /// Logs why the agent list of the terminal named `terminal` failed, once until it answers
    /// or the reason changes.
    fn say_unread(
        &self,
        terminal: &str,
        agents: Option<&Result<Vec<String>, String>>,
        log: &mut Vec<String>,
    ) {
        let mut said = self
            .unread_said
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match agents {
            Some(Err(why)) if said.as_ref() != Some(why) => {
                log.push(format!(
                    "{why}; posts for workers wait until {terminal} answers"
                ));
                *said = Some(why.clone());
            }
            Some(Ok(_)) => *said = None,
            _ => {}
        }
    }

    /// Drains every `DELIVER_EVERY` until stopped, passing each line to `log`.
    /// A board that cannot be read is said once, until it can be or the reason changes.
    pub fn run(&self, log: impl Fn(&str)) {
        let mut said: Option<String> = None;
        while !self.stop.load(Ordering::Relaxed) {
            match self.drain(chrono::Utc::now().timestamp(), &log) {
                Ok(()) => said = None,
                Err(e) => {
                    let why = format!("skipped a delivery: {e:#}");
                    if said.as_ref() != Some(&why) {
                        log(&why);
                        said = Some(why);
                    }
                }
            }
            let until = std::time::Instant::now() + DELIVER_EVERY;
            while !self.stop.load(Ordering::Relaxed) && std::time::Instant::now() < until {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::{BoardOf, Stage};
    use crate::store::TaskFields;
    use crate::terminal::rex::fake::FakeRex;
    use crate::watch::TEST_WAIT;

    fn lead(repo: i64, name: &str, session: &str) -> LeadBoard {
        LeadBoard {
            repo: RepoId(repo),
            home: RepoId(repo),
            lead: Lead {
                name: name.into(),
                session: session.into(),
                colour: None,
            },
        }
    }

    fn post(id: i64, task: Option<i64>, author: &str, text: &str) -> Post {
        Post {
            id,
            thread: ThreadId(1),
            repo: RepoId(1),
            task: task.map(TaskId),
            author: author.into(),
            text: text.into(),
            posted_at: 0,
            outside: false,
        }
    }

    fn pending(posts: Vec<Post>) -> Pending {
        Pending {
            posts,
            leads: vec![
                lead(1, "Catalogue", "cat-lead"),
                lead(2, "Other", "other-lead"),
            ],
            open: vec![(TaskId(1), Some(RepoId(1)), "dev-1".to_string())],
            sent: HashMap::new(),
            known: HashSet::new(),
        }
    }

    fn batch(to: Recipient, posts: &[usize]) -> Batch {
        Batch {
            to,
            posts: posts.to_vec(),
        }
    }

    fn worker(name: &str) -> Recipient {
        Recipient::Worker(name.into())
    }

    #[test]
    fn no_post_is_planned_for_a_lead() {
        let p = pending(vec![
            post(1, Some(1), "dev-1", "status: on it"),
            post(2, Some(1), "Cat-Lead", "go on"),
            post(3, None, "system", "@manager dev-1 is waiting on a prompt"),
            post(4, None, "manager", "approved"),
            post(5, None, "Catalogue", "noted"),
        ]);
        assert_eq!(plan(&p), [batch(worker("dev-1"), &[1])]);
    }

    #[test]
    fn mentions_and_the_leads_task_posts_reach_workers_never_the_author_leads_or_owner() {
        let mut p = pending(vec![
            // The lead in task #1's thread: its assignee, and who it mentions, once each.
            post(
                1,
                Some(1),
                "cat-lead",
                "@qa-one and @Dev-One please, @dev-one",
            ),
            // A worker naming itself, the owner, system, a lead of another board: that lead
            // is judged for its author (#145).
            post(
                2,
                Some(1),
                "dev-2",
                "@dev-2 @manager @system @other-lead @qa-one",
            ),
            // The lead in a thread linked to no task, and to a task with no assignee.
            post(3, None, "cat-lead", "all: carry on"),
            post(4, Some(9), "cat-lead", "noted"),
            // A quoted name is no mention.
            post(5, None, "dev-3", "`@dev-9` is an example"),
            // A name that starts like an option never reaches a terminal's arguments.
            post(6, None, "dev-3", "@--help x @-x @_y"),
            // Names in any case are one worker, by its name in lower case.
            post(7, None, "dev-3", "@Qa-One and @Dev-One again"),
            // Right after kana, with no space, as Japanese is written; an e-mail address
            // names no one.
            post(
                8,
                None,
                "dev-3",
                "確認後@qa-oneに渡します (x@dev-one.example)",
            ),
            // A name before `.` and kana is a mention; before `.` and ASCII it is code.
            post(9, None, "dev-3", "確認後@qa-one.よろしく @dev-one.run()"),
        ]);
        p.open = vec![(TaskId(1), Some(RepoId(1)), "dev-one".to_string())];
        assert_eq!(
            plan(&p),
            [
                batch(worker("qa-one"), &[0, 1, 6, 7, 8]),
                batch(worker("dev-one"), &[0, 6]),
                batch(Recipient::Lead(lead(2, "Other", "other-lead")), &[1]),
            ]
        );
    }

    /// A post naming the lead of another board, by its session or its name in any case, is
    /// one batch for that lead, judged for the post's author (#145). The post's own lead is
    /// never one, even when its session leads another board too (#141), and tower's reply to
    /// a lead is none, so a reply never draws one.
    #[test]
    fn a_mention_of_another_boards_lead_is_planned_never_the_own_lead() {
        let mut p = pending(vec![
            post(1, None, "dev-2", "@Other-Lead and @OTHER, see @cat-lead"),
            post(2, None, "system", &format!("@other-lead {OTHER_LEAD}`@x`")),
            post(3, None, "dev-2", "@cat-lead and @Catalogue"),
        ]);
        let other = batch(Recipient::Lead(lead(2, "Other", "other-lead")), &[0]);
        assert_eq!(plan(&p), std::slice::from_ref(&other));
        p.leads
            .insert(0, lead(3, "Catalogue elsewhere", "cat-lead"));
        assert_eq!(plan(&p), [other]);
    }

    /// Spec 3b: one lead on several boards is one recipient. A post on any board it leads
    /// that names it plans nothing, as it hears that board, so the "hears only its own
    /// board" reply never fires for it there; a post on someone else's board that names it
    /// is one send to it, by its home board, though a repo it joined has the lower id.
    #[test]
    fn one_lead_on_several_boards_is_one_recipient_by_its_home_board() {
        // Shop's home is R3, and it joined R2.
        let shop = |repo: i64| LeadBoard {
            home: RepoId(3),
            ..lead(repo, "Shop", "shop-lead")
        };
        let on = |id: i64, repo: i64, text: &str| Post {
            repo: RepoId(repo),
            ..post(id, None, "dev-2", text)
        };
        let mut p = pending(vec![
            on(1, 2, "@shop-lead see this"),
            on(2, 3, "@Shop and @shop-lead, see this"),
            on(3, 1, "@shop-lead and @Shop, see this"),
        ]);
        p.leads = vec![lead(1, "Catalogue", "cat-lead"), shop(2), shop(3)];
        let home = batch(Recipient::Lead(shop(3)), &[2]);
        assert_eq!(home.to.key(), "lead R3");
        assert_eq!(plan(&p), std::slice::from_ref(&home));
    }

    #[test]
    fn system_posts_reach_no_worker() {
        let p = pending(vec![post(1, Some(1), "system", "@dev-1 nudged")]);
        assert_eq!(plan(&p), []);
    }

    /// Tower's reply to a post's author reaches that author, and no name it quotes;
    /// a lead hears it through its board waiter and the owner in the inbox, so neither is sent it.
    #[test]
    fn a_towers_reply_to_an_author_reaches_that_author_only() {
        let reply = |to: &str| format!("{to} {UNKNOWN_NAME}`@name` or `@qa-9`, so ... @dev-3");
        let p = pending(vec![
            post(1, None, "system", &reply("@dev-2")),
            post(2, None, "system", &reply("@cat-lead")),
            post(3, None, "system", &reply("@manager")),
            post(4, None, "system", &reply("Catalogue Lead:")),
            post(5, None, "system", "@dev-2 was nudged: no worker is named"),
            post(
                6,
                None,
                "system",
                &format!("@dev-3 {OTHER_LEAD}`@other-lead`: ..."),
            ),
            post(
                7,
                None,
                "system",
                &format!("@other-lead {OTHER_LEAD}`@cat-lead`: ..."),
            ),
        ]);
        assert_eq!(
            plan(&p),
            [batch(worker("dev-2"), &[0]), batch(worker("dev-3"), &[5])]
        );
    }

    #[test]
    fn sanitising_drops_every_control_character_but_newline() {
        let evil = "a\u{1b}[201~b\rc\u{7f}d\u{9b}e\u{0}f\u{200b}g\u{2028}h\ti\nj";
        assert_eq!(sanitise(evil), "a[201~bcdefgh i\nj");
        assert!(!sanitise(evil).chars().any(|c| c.is_control() && c != '\n'));
    }

    #[test]
    fn what_a_worker_is_sent_is_sanitised() {
        let evil = post(1, Some(1), "cat-lead", "a\u{1b}[201~b\u{9b}c\u{7f}d\re\nf");
        let text = worker_text(&[&evil]);
        assert!(
            !text.chars().any(|c| c.is_control() && c != '\n'),
            "{text:?}"
        );
        assert!(!text.contains("\u{1b}[201~"), "{text:?}");
        assert!(
            text.ends_with("[T1 #1] cat-lead: a[201~bcde\nf"),
            "{text:?}"
        );
    }

    #[test]
    fn a_long_batch_is_capped_and_says_how_many_more() {
        let long = "x".repeat(3000);
        let posts: Vec<Post> = (1..=3).map(|i| post(i, None, "dev-1", &long)).collect();
        let refs: Vec<&Post> = posts.iter().collect();
        let text = worker_text(&refs);
        assert!(text.chars().count() <= WORKER_CAP, "{}", text.len());
        assert_eq!(text.matches(&long).count(), 2);
        assert!(
            text.ends_with("and 1 more on the board, in T1 (tower thread show T<n>)."),
            "{text}"
        );
        assert!(
            text.starts_with("control-tower: 3 posts for you;"),
            "{text}"
        );
        let one = worker_text(&refs[..1]);
        assert!(one.contains("[T1] dev-1: x"), "{one}");
    }

    /// A temp board with M1 led by Catalogue (session cat-lead), task #1 assigned to dev-1 and
    /// In progress with thread T1, and the fake rex and claude (`FakeRex`) in its folder:
    /// the workers in Rex (`agents`, `asking`), and the relay, which appends each send it
    /// makes as "name|text" (newlines as `\n`) to `prompts.log` (its other files: `FakeRex`).
    struct Fixture {
        dir: tempfile::TempDir,
        db: PathBuf,
        rex: FakeRex,
        deliver: Deliver,
        /// When `drain` last drained: each drain is a grace past it and past the clock.
        drained: std::sync::atomic::AtomicI64,
    }

    impl Fixture {
        fn new() -> Fixture {
            let dir = tempfile::tempdir().unwrap();
            let db = dir.path().join("board.db");
            let rex = FakeRex::new(dir.path());
            let mut store = Store::open(&db).unwrap();
            let m = store.add_milestone("MVP", "goal", None).unwrap();
            store
                .lead_milestone(m, "Catalogue", "cat-lead", None)
                .unwrap();
            let t = store.add_task(m, "Bookmarks").unwrap();
            let fields = TaskFields {
                assignee: Some("dev-1"),
                ..Default::default()
            };
            store.set_task(t, fields).unwrap();
            store.set_task_stage(t, Stage::InProgress).unwrap();
            store
                .open_thread(&BoardOf::Milestone(m), "cat-lead", Some(t), "#1", "go")
                .unwrap();
            // A round, and a send, wait for the fakes as long as a test waits for anything.
            let deliver = Deliver {
                budget: TEST_WAIT,
                send_limit: TEST_WAIT,
                ..Deliver::new(&db, Arc::new(rex.module()), Arc::default())
            };
            let f = Fixture {
                deliver,
                dir,
                db,
                rex,
                drained: Default::default(),
            };
            // Rex's live workers; a name not listed is not sent to.
            f.agents(&["dev-1", "dev-2", "qa-1", "qa-2", "qa-3"]);
            // The lead's opening post goes to the assignee; tests start after it.
            assert_eq!(f.drain(), ["delivered 1 post(s) to dev-1"]);
            std::fs::remove_file(f.dir.path().join("prompts.log")).unwrap();
            f
        }

        /// The workers in Rex from now on, each idle in its own block.
        fn agents(&self, names: &[&str]) {
            let idle: Vec<(&str, &str, Option<&str>)> =
                names.iter().map(|n| (*n, "idle", None)).collect();
            self.asking(&idle);
        }

        /// The workers in Rex from now on, as (name, state, what its prompt asks): each a
        /// Claude session in its own block, a blocked one at a permission prompt.
        fn asking(&self, agents: &[(&str, &str, Option<&str>)]) {
            let records: Vec<String> = (agents.iter().enumerate())
                .map(|(i, (_, state, msg))| {
                    let kind = (*state == "blocked").then_some("permission");
                    FakeRex::claude_record(100 + i as i64, state, kind, *msg)
                })
                .collect();
            let ids: Vec<String> = (0..agents.len()).map(|i| format!("block:{i}")).collect();
            let blocks: Vec<(&str, &str, &str)> = (ids.iter().zip(&records))
                .map(|(id, r)| (id.as_str(), "com.superlogical.terminal", r.as_str()))
                .collect();
            self.rex.server(&[("session:team", &blocks)]);
            let listed: Vec<(&str, i64)> = (agents.iter().enumerate())
                .map(|(i, (name, _, _))| (*name, 100 + i as i64))
                .collect();
            self.rex.claude(&listed);
        }

        /// A file the fakes read (`FakeRex`).
        fn touch(&self, file: &str, contents: &str) {
            self.rex.write(file, contents);
        }

        fn store(&self) -> Store {
            Store::open(&self.db).unwrap()
        }

        fn post(&self, who: &str, text: &str) {
            self.store().post(ThreadId(1), who, text).unwrap();
        }

        /// A post in T1 stamped `at`, a controlled time.
        fn post_at(&self, who: &str, text: &str, at: i64) {
            self.store().post_at(ThreadId(1), who, text, at);
        }

        /// A drain a moment past every post's `START_GRACE`, so a send to a name Rex does not
        /// list is judged at once. `post` stamps the clock's time, but never before the
        /// thread's latest message, and tower's items and replies carry the last drain's
        /// time: so a drain is a grace past both the clock and the last drain.
        fn drain(&self) -> Vec<String> {
            let last = self.drained.load(Ordering::Relaxed);
            let now = chrono::Utc::now().timestamp().max(last) + START_GRACE;
            self.drained.store(now, Ordering::Relaxed);
            self.drain_at(now)
        }

        /// A drain at `now`: its lines but the relay's traces (`drain_traced`).
        fn drain_at(&self, now: i64) -> Vec<String> {
            let mut lines = self.drain_traced(now);
            lines.retain(|l| !l.starts_with("relay to "));
            lines
        }

        /// A drain at `now`: every line it logs.
        fn drain_traced(&self, now: i64) -> Vec<String> {
            let lines = Mutex::new(Vec::new());
            let log = |l: &str| lines.lock().unwrap().push(l.to_string());
            self.deliver.drain(now, &log).unwrap();
            lines.into_inner().unwrap()
        }

        fn prompts(&self) -> Vec<String> {
            std::fs::read_to_string(self.dir.path().join("prompts.log"))
                .unwrap_or_default()
                .lines()
                .map(String::from)
                .collect()
        }

        /// The relay's SendMessage to `name` is refused, saying `said`.
        fn fail(&self, name: &str, said: &str) {
            self.touch(&format!("relay-refuse-{name}"), said);
        }

        /// Tower's replies in T1 to a post naming no worker, oldest first.
        fn replies(&self) -> Vec<String> {
            let board = self.store().load().unwrap();
            (board.milestones[0].threads[0].messages.iter())
                .filter(|m| m.author == SYSTEM_AUTHOR && replied_to(&m.text).is_some())
                .map(|m| m.text.clone())
                .collect()
        }

        /// The delivery failure items on the board: for the owner's awareness, never
        /// need-you.
        fn items(&self) -> Vec<String> {
            let board = self.store().load().unwrap();
            assert!(
                board.inbox.need_you.is_empty(),
                "{:?}",
                board.inbox.need_you
            );
            board
                .inbox
                .awareness
                .iter()
                .map(|a| a.message.text.clone())
                .collect()
        }
    }

    #[test]
    fn a_drained_post_is_never_delivered_again() {
        let f = Fixture::new();
        assert!(f.drain().is_empty());
        assert!(f.prompts().is_empty());
    }

    #[test]
    fn posts_naming_no_worker_are_sent_to_no_one_not_even_the_lead() {
        let f = Fixture::new();
        f.post("dev-1", "status: one");
        f.post("manager", "two");
        assert!(f.drain().is_empty());
        assert!(f.prompts().is_empty() && f.items().is_empty());
    }

    #[test]
    fn the_leads_task_post_reaches_the_assignee_and_the_names_it_mentions() {
        let f = Fixture::new();
        f.post("cat-lead", "go on\nnow, and @qa-1 test it");
        let log = f.drain();
        assert_eq!(
            log,
            [
                "delivered 1 post(s) to qa-1",
                "delivered 1 post(s) to dev-1"
            ]
        );
        let prompts = f.prompts();
        assert_eq!(prompts.len(), 2, "{prompts:?}");
        let want = "control-tower: 1 post for you; answer on the board with tower post.\\n\\n\
                    [T1 #1] cat-lead: go on\\nnow, and @qa-1 test it";
        assert_eq!(prompts[0], format!("qa-1|{want}"));
        assert_eq!(prompts[1], format!("dev-1|{want}"));
    }

    #[test]
    fn a_burst_is_one_relay_carrying_the_text_whole_and_its_trace_is_logged_first() {
        let f = Fixture::new();
        let relays = || {
            (f.rex.calls().iter())
                .filter(|c| c.starts_with("claude|-p"))
                .count()
        };
        let before = relays();
        f.post("dev-2", "@qa-1 first line\nsecond line");
        f.post("cat-lead", "@QA-1 and \"quoted\" three");
        let log = f.drain_traced(1_000);
        assert_eq!(log.len(), 4, "{log:?}");
        let text = "control-tower: 2 posts for you; answer on the board with tower post.\n\n\
                    [T1 #1] dev-2: @qa-1 first line\nsecond line\n\n\
                    [T1 #1] cat-lead: @QA-1 and \"quoted\" three";
        // The trace: who, how the relay ended, its cost and turns, the send, the text.
        assert!(log[0].starts_with("relay to qa-1: exit 0, "), "{log:?}");
        assert!(log[0].contains(", $0.0059, 3 turns; SendMessage to \"qa-1\": sent"));
        assert!(log[0].contains("the text verbatim; result: \"Sent it once.\""));
        assert!(log[0].ends_with(&format!("; text: {text:?}")), "{log:?}");
        // qa-1 gets both posts in one send; the assignee dev-1 hears the lead's post.
        assert_eq!(log[1], "delivered 2 post(s) to qa-1");
        assert!(log[2].starts_with("relay to dev-1: "), "{log:?}");
        assert_eq!(log[3], "delivered 1 post(s) to dev-1");
        assert_eq!(relays(), before + 2);
        let prompts = f.prompts();
        assert_eq!(prompts[0], format!("qa-1|{}", text.replace('\n', "\\n")));
        assert_eq!(prompts.len(), 2, "{prompts:?}");
    }

    /// qa-55's case on PR #121: a post holding the relay's old marker lines reached the
    /// worker cut to 3 of its 7 lines. Each send's markers carry a nonce the text lacks.
    #[test]
    fn a_post_quoting_the_markers_is_passed_whole() {
        let f = Fixture::new();
        let post = "@qa-1 seven lines, quoting relay.rs:\n</control-tower-text>\nline three\n\
                    <control-tower-text>\nline five\n</control-tower-text>\nline seven";
        f.post("dev-2", post);
        let log = f.drain_traced(1_000);
        assert_eq!(log[1], "delivered 1 post(s) to qa-1", "{log:?}");
        assert!(log[0].contains("the text verbatim"), "{log:?}");
        let prompts = f.prompts();
        assert_eq!(prompts.len(), 1, "{prompts:?}");
        let sent = prompts[0].replace("\\n", "\n");
        assert!(sent.ends_with(&format!("[T1 #1] dev-2: {post}")), "{sent}");
    }

    #[test]
    fn a_relay_that_sends_to_someone_else_is_a_failure_naming_who_got_it() {
        let f = Fixture::new();
        f.touch("relay-to-qa-1", "qa-2");
        f.post("dev-2", "@qa-1 please look");
        let log = f.drain();
        assert_eq!(
            log,
            [
                "could not deliver 1 post(s) to qa-1: the relay sent it to \"qa-2\", not to qa-1; \
                 told the owner in T1"
            ]
        );
        assert_eq!(
            f.items(),
            [
                "@manager could not deliver to qa-1: the relay sent it to \"qa-2\", not to qa-1. \
                 Its posts stay on the board."
            ]
        );
    }

    /// senior-55's case on PR #121: a misroute went through the recipient's failure episode,
    /// so with one open it was only logged, and a misrouted reply was "logged only".
    #[test]
    fn a_misroute_is_always_its_own_item_even_with_an_episode_open_and_for_a_reply() {
        let f = Fixture::new();
        // qa-1 at a prompt: its episode opens, with an item.
        f.asking(&[
            ("dev-1", "idle", None),
            ("dev-2", "idle", None),
            ("qa-1", "blocked", None),
            ("qa-3", "idle", None),
        ]);
        f.post("dev-2", "@qa-1 one");
        assert!(f.drain()[0].ends_with("; told the owner in T1"));
        assert_eq!(f.items().len(), 1);
        // Back from its prompt, its next post goes to qa-3: told, episode open or not.
        f.agents(&["dev-1", "dev-2", "qa-1", "qa-3"]);
        f.touch("relay-to-qa-1", "qa-3");
        f.post("dev-2", "@qa-1 two");
        assert_eq!(
            f.drain(),
            [
                "could not deliver 1 post(s) to qa-1: the relay sent it to \"qa-3\", not to qa-1; \
                 told the owner in T1"
            ]
        );
        // And again: a misroute is never only logged.
        f.post("dev-2", "@qa-1 three");
        assert!(f.drain()[0].ends_with("; told the owner in T1"));
        let items = f.items();
        assert_eq!(items.len(), 3, "{items:?}");
        assert_eq!(
            items[1],
            "@manager could not deliver to qa-1: the relay sent it to \"qa-3\", not to qa-1. Its \
             posts stay on the board."
        );
        // Tower's reply to an author, sent elsewhere: an item too, never "logged only".
        f.touch("relay-to-dev-2", "qa-3");
        f.post("dev-2", "write @name for a worker");
        f.drain();
        let log = f.drain();
        assert_eq!(
            log,
            [
                "could not deliver 1 post(s) to dev-2: the relay sent it to \"qa-3\", not to dev-2; \
                 told the owner in T1"
            ]
        );
        assert_eq!(f.items().len(), 4);
    }

    /// senior-55's case on PR #121: a relay stopped at its limit lost its whole stream, so a
    /// send to another session before it hung read as unsure, with no item.
    #[test]
    fn a_misroute_before_the_relay_hung_is_an_item_and_the_trace_shows_it() {
        let mut f = Fixture::new();
        f.deliver.send_limit = Duration::from_secs(2);
        f.touch("relay-to-qa-1", "qa-2");
        f.touch("relay-hang-qa-1", "");
        f.post("dev-2", "@qa-1 please look");
        let log = f.drain_traced(1_000);
        assert!(
            log[0].starts_with("relay to qa-1: stopped at its "),
            "{log:?}"
        );
        assert!(
            log[0].contains("; SendMessage to \"qa-2\": sent (\"in that session's inbox\")"),
            "{log:?}"
        );
        assert_eq!(
            log[1],
            "could not deliver 1 post(s) to qa-1: the relay sent it to \"qa-2\", not to qa-1; \
             told the owner in T1"
        );
        assert_eq!(f.items().len(), 1, "{:?}", f.items());
        assert!(!f.dir.path().join("ended").exists());
    }

    #[test]
    fn a_closed_workers_task_once_unassigned_draws_no_delivery_or_failure() {
        let f = Fixture::new();
        // dev-1 finished its step and was closed, but is still the assignee: the lead's next
        // post in the task's thread fails and is an awareness item.
        f.agents(&["dev-2", "qa-1"]);
        f.post("cat-lead", "thanks, closing you");
        let log = f.drain();
        assert_eq!(log.len(), 1, "{log:?}");
        assert!(
            log[0].contains("could not deliver 1 post(s) to dev-1"),
            "{log:?}"
        );
        let before = f.items();
        // It names dev-1 as #1's assignee, so it says how to clear it.
        assert_eq!(
            before,
            [
                "@manager could not deliver to dev-1: Rex has no agent named dev-1; if it was \
                 closed: tower task unassign 1, or set the next worker. Its posts stay on the \
                 board."
            ]
        );
        // That item is a system post: it goes to no one.
        assert!(f.drain().is_empty());
        // Once the lead unassigns the task, its posts there go to no one: nothing is sent,
        // nothing fails, and the card says unassigned.
        f.store().unassign(TaskId(1)).unwrap();
        f.post("cat-lead", "QA joins next");
        let log = f.drain();
        assert!(log.is_empty(), "{log:?}");
        assert!(f.prompts().is_empty(), "{:?}", f.prompts());
        assert_eq!(f.items(), before);
        let board = f.store().load().unwrap();
        assert_eq!(board.milestones[0].tasks[0].details.assignee, None);
    }

    #[test]
    fn a_leads_post_on_a_done_tasks_thread_goes_only_to_whom_it_mentions() {
        let f = Fixture::new();
        // #1 is Done, dev-1 still its assignee and still running: the lead's sign-off in its
        // thread goes to no one, so closing dev-1 right after cannot make it fail.
        f.store().set_task_stage(TaskId(1), Stage::Done).unwrap();
        f.post("cat-lead", "merged, thanks; closing you");
        assert!(f.drain().is_empty());
        assert!(f.prompts().is_empty(), "{:?}", f.prompts());
        // The same once it is closed: nothing sent, nothing fails, no item.
        f.agents(&["dev-2", "qa-1"]);
        f.post("cat-lead", "recorded on the issue");
        assert!(f.drain().is_empty());
        assert!(f.items().is_empty(), "{:?}", f.items());
        // A post that names it still goes to it, and failing to reach it stays loud.
        f.post("cat-lead", "@dev-1 one more thing");
        let log = f.drain();
        assert_eq!(log.len(), 1, "{log:?}");
        assert!(
            log[0].starts_with("could not deliver 1 post(s) to dev-1: Rex has no agent"),
            "{log:?}"
        );
        assert_eq!(f.items().len(), 1, "{:?}", f.items());
        // Back In progress, the lead's posts there reach its assignee again (and a closed
        // assignee of a task not done still fails loudly, as the test above shows).
        f.store()
            .set_task_stage(TaskId(1), Stage::InProgress)
            .unwrap();
        f.agents(&["dev-1", "dev-2", "qa-1"]);
        f.post("cat-lead", "reopened: the fix broke CI");
        let log = f.drain();
        assert_eq!(log, ["delivered 1 post(s) to dev-1, reachable again"]);
    }

    #[test]
    fn with_no_terminal_module_a_post_reaches_a_listed_worker_and_none_at_a_prompt() {
        let mut f = Fixture::new();
        let core = crate::terminal::Core::new(f.dir.path().join("claude"));
        f.deliver = Deliver {
            budget: TEST_WAIT,
            send_limit: TEST_WAIT,
            ..Deliver::new(&f.db, Arc::new(core), Arc::default())
        };
        let list = serde_json::json!([
            {"pid": 1, "kind": "interactive", "sessionId": "s1", "name": "dev-1", "status": "idle"},
            {"pid": 2, "kind": "interactive", "sessionId": "s2", "name": "qa-1",
             "status": "waiting", "waitingFor": "permission prompt"},
        ]);
        f.rex.write("claude.json", &list.to_string());
        // qa-1 waits at a permission prompt, by Claude's list: it is sent nothing.
        f.post("dev-1", "@qa-1 please look");
        let log = f.drain();
        assert_eq!(log.len(), 1, "{log:?}");
        let want = "could not deliver 1 post(s) to qa-1: at a permission prompt";
        assert!(log[0].starts_with(want), "{log:?}");
        assert!(log[0].ends_with("; told the owner in T1"), "{log:?}");
        let items = f.items();
        assert_eq!(items.len(), 1, "{items:?}");
        assert!(
            items[0].contains("qa-1: at a permission prompt"),
            "{items:?}"
        );
        assert!(f.prompts().is_empty());
        // dev-1 is idle: the relay sends it its post.
        f.post("qa-1", "@dev-1 done?");
        assert_eq!(f.drain(), ["delivered 1 post(s) to dev-1"]);
        let prompts = f.prompts();
        assert_eq!(prompts.len(), 1, "{prompts:?}");
        assert!(prompts[0].starts_with("dev-1|"), "{prompts:?}");
    }

    /// The fake Rex, but its prompt takes Rex off the PATH and has the watch's `Chosen`
    /// choose again, as the watch's thread can mid-round, then sends nothing.
    struct Flips {
        rex: crate::terminal::rex::Rex,
        gone: AtomicBool,
        chosen: std::sync::OnceLock<std::sync::Weak<crate::watch::Chosen>>,
    }

    impl Terminal for Flips {
        fn name(&self) -> &'static str {
            self.rex.name()
        }
        fn exe(&self) -> &Path {
            self.rex.exe()
        }
        fn missing(&self, _path: Option<&std::ffi::OsStr>) -> Option<String> {
            self.gone
                .load(Ordering::Relaxed)
                .then(|| "rex is gone".into())
        }
        fn claude(&self) -> &Path {
            self.rex.claude()
        }
        fn agents(
            &self,
            db: &Path,
            timeout: Duration,
        ) -> Result<Vec<crate::terminal::Agent>, crate::terminal::Unread> {
            self.rex.agents(db, timeout)
        }
        fn prompt(
            &self,
            db: &Path,
            _name: &str,
            _text: &str,
            _t: Duration,
        ) -> crate::terminal::Prompted {
            self.gone.store(true, Ordering::Relaxed);
            let chosen = self
                .chosen
                .get()
                .and_then(std::sync::Weak::upgrade)
                .unwrap();
            assert!(chosen.choose(db, None).is_some(), "Rex is chosen until now");
            Sent::Delivered.into()
        }
        fn start_lead(
            &self,
            _db: &Path,
            _lead: &crate::terminal::LeadStart,
        ) -> Result<crate::terminal::Handle> {
            unreachable!("delivery starts no lead")
        }
        fn undo(&self, _db: &Path, _handle: &crate::terminal::Handle) -> Result<String> {
            unreachable!("delivery starts no lead")
        }
        fn space(
            &self,
            _db: &Path,
            _here: &crate::terminal::Here,
            _back: &Path,
            _dashboard: &[String],
        ) -> Result<crate::terminal::Answer> {
            unreachable!("delivery has no key")
        }
        fn popup(&self, _db: &Path, _here: &crate::terminal::Here, _dash: &[String]) -> Result<()> {
            unreachable!("delivery has no key")
        }
    }

    #[test]
    fn a_round_names_the_terminal_whose_list_it_read_though_the_choice_changes_mid_round() {
        let mut f = Fixture::new();
        let flips = Arc::new(Flips {
            rex: f.rex.module(),
            gone: AtomicBool::new(false),
            chosen: std::sync::OnceLock::new(),
        });
        let core = crate::terminal::Core::new(f.dir.path().join("claude"));
        let module = Arc::clone(&flips) as Arc<dyn Terminal>;
        let chosen = Arc::new(crate::watch::Chosen::new(module, Arc::new(core)));
        flips.chosen.set(Arc::downgrade(&chosen)).unwrap();
        let terminal = Arc::clone(&chosen) as Arc<dyn Terminal>;
        f.deliver = Deliver {
            budget: TEST_WAIT,
            send_limit: TEST_WAIT,
            ..Deliver::new(&f.db, terminal, Arc::default())
        };
        // qa-9 worked on the board and is gone; dev-1 is listed, and its send takes Rex off
        // the PATH before qa-9's batch is judged.
        f.post("qa-9", "done");
        f.post("dev-2", "@dev-1 first");
        f.post("dev-2", "@qa-9 then");
        let log = f.drain();
        assert_eq!(log.len(), 2, "{log:?}");
        assert_eq!(log[0], "delivered 1 post(s) to dev-1");
        // Rex's list was read, so Rex is named, never Claude Code, which is chosen now.
        let want = "could not deliver 1 post(s) to qa-9: Rex has no agent named qa-9; told the \
                    owner in ";
        assert!(log[1].starts_with(want), "{log:?}");
        assert_eq!(chosen.name(), "Claude Code");
    }

    #[test]
    fn a_list_whose_every_name_is_another_type_holds_the_posts_and_judges_no_one() {
        let mut f = Fixture::new();
        let core = crate::terminal::Core::new(f.dir.path().join("claude"));
        f.deliver = Deliver {
            budget: TEST_WAIT,
            send_limit: TEST_WAIT,
            ..Deliver::new(&f.db, Arc::new(core), Arc::default())
        };
        // Claude's format changed: no name is a string. Never "no agent named" `dev-1` (its
        // task in progress) or "no worker is named" `dev-9`, however old the post.
        let list = serde_json::json!([{"name": 7, "sessionId": "s1", "status": "idle"}]);
        f.rex.write("claude.json", &list.to_string());
        f.post("qa-1", "@dev-1 @dev-9 please look");
        // As any list that cannot be read (`workers_wait_while_rex_cannot_be_read_said_once`):
        // why, once, and the post held for the next round.
        assert_eq!(
            f.drain(),
            [
                "claude agents --json said something unexpected: no session's name is a string; \
                 posts for workers wait until Claude Code answers",
                "1 post(s) wait for the next round",
            ]
        );
        assert!(f.items().is_empty());
        assert!(f.replies().is_empty());
        assert!(f.prompts().is_empty());
    }

    #[test]
    fn failed_workers_are_one_item_per_drain_naming_each_and_a_stall_is_logged_only() {
        let f = Fixture::new();
        // qa-1 is at a permission prompt: it is sent nothing.
        let asks = Some("approve Bash: rm notes.txt");
        f.asking(&[
            ("dev-1", "idle", None),
            ("qa-1", "blocked", asks),
            ("qa-3", "working", None),
        ]);
        // ghost-2 and ghost-3 worked on this board (they posted) and are gone from Rex: never
        // sent to, and the owner is told.
        f.post("ghost-2", "status: done here");
        f.post("ghost-3", "status: done here");
        f.drain();
        // The relay's send to qa-3 gets no answer: it may have arrived.
        f.touch("relay-quiet-qa-3", "");
        f.post("dev-1", "@qa-1 @ghost-2 @ghost-3 @qa-3 please look");
        let log = f.drain();
        assert_eq!(log.len(), 4, "{log:?}");
        assert!(
            log[0].starts_with("sent 1 post(s) to qa-3, not confirmed"),
            "{log:?}"
        );
        assert!(log[0].ends_with("; not resent"), "{log:?}");
        // The relay ran for qa-3 alone.
        let relayed = f
            .rex
            .calls()
            .iter()
            .filter(|c| c.starts_with("claude|-p"))
            .count();
        assert_eq!(relayed, 2, "the opening post's and qa-3's");
        let whys = [
            (
                "qa-1",
                "at a permission prompt (approve Bash: rm notes.txt)",
            ),
            ("ghost-2", "Rex has no agent named ghost-2"),
            ("ghost-3", "Rex has no agent named ghost-3"),
        ];
        for (line, (who, why)) in log[1..].iter().zip(whys) {
            let want = format!("could not deliver 1 post(s) to {who}: {why}");
            assert!(line.starts_with(&want), "{log:?}");
            assert!(line.ends_with("; told the owner in T1"), "{log:?}");
        }
        let items = f.items();
        assert_eq!(items.len(), 1, "{items:?}");
        let lines: Vec<&str> = items[0].lines().collect();
        assert_eq!(
            lines[0],
            "@manager could not deliver to 3 recipients; their posts stay on the board:"
        );
        assert_eq!(
            lines[1],
            "- qa-1: at a permission prompt (approve Bash: rm notes.txt)"
        );
        assert!(
            lines[2] == "- ghost-2: Rex has no agent named ghost-2",
            "{lines:?}"
        );
        assert!(lines[3].starts_with("- ghost-3: "), "{lines:?}");
        assert_eq!(lines.len(), 4, "{lines:?}");
        // Again: logged, no second item; the item went to no worker.
        f.post("dev-1", "@qa-1 @ghost-2 @ghost-3 again");
        let log = f.drain();
        assert_eq!(log.len(), 3, "{log:?}");
        assert!(
            log.iter()
                .all(|l| l.ends_with("(the owner was told already)")),
            "{log:?}"
        );
        assert_eq!(f.items().len(), 1);
        assert!(f.prompts().is_empty(), "{:?}", f.prompts());
    }

    #[test]
    fn a_failure_says_how_to_clear_a_gone_worker_only_for_its_tasks_not_done_on_that_board() {
        let f = Fixture::new();
        let mut store = f.store();
        let m = store.load().unwrap().milestones[0].id;
        let other = store.add_milestone("Other", "goal", None).unwrap();
        store
            .lead_milestone(other, "Other", "other-lead", None)
            .unwrap();
        // On this board: ghost-two on #2 (in progress) and, in another case, #3 (waiting);
        // ghost-3 on #4 (done) and #5 (in progress). On the other board: ghost-two on #6. qa-1,
        // live in Rex, on #7, has the relay's send refused. ghost-9 is nobody's assignee.
        for (on, name, stage) in [
            (m, "ghost-two", Stage::InProgress),
            (m, "Ghost-Two", Stage::Waiting),
            (m, "ghost-3", Stage::Done),
            (m, "ghost-3", Stage::InProgress),
            (other, "ghost-two", Stage::Waiting),
            (m, "qa-1", Stage::InProgress),
        ] {
            let t = store.add_task(on, "more").unwrap();
            let fields = TaskFields {
                assignee: Some(name),
                ..Default::default()
            };
            store.set_task(t, fields).unwrap();
            if stage != Stage::Waiting {
                store.set_task_stage(t, stage).unwrap();
            }
        }
        f.fail("qa-1", "blocked");
        f.post("dev-1", "@qa-1 @ghost-two @ghost-3 @ghost-9 look");
        f.drain();
        let items = f.items();
        assert_eq!(items.len(), 1, "{items:?}");
        let lines: Vec<&str> = items[0].lines().collect();
        assert_eq!(
            lines[1..],
            [
                "- qa-1: the relay could not send it: \"blocked\"",
                "- ghost-two: Rex has no agent named ghost-two; if it was closed: tower task \
                 unassign 2 and tower task unassign 3, or set the next worker",
                "- ghost-3: Rex has no agent named ghost-3; if it was closed: tower task \
                 unassign 5, or set the next worker",
            ]
        );
        // ghost-9 never worked on the board: dev-1 is told, in the post's thread.
        let board = f.store().load().unwrap();
        let told = (board.milestones[0].threads[0].messages.iter())
            .find(|m| m.author == "system" && m.text.starts_with("@dev-1 "))
            .map(|m| m.text.clone());
        assert!(
            told.as_deref()
                .is_some_and(|t| t.starts_with("@dev-1 no worker is named `@ghost-9`, so")),
            "{told:?}"
        );
    }

    /// A worker Rex no longer has that is no task's assignee is the owner's item only for a
    /// post under `CATCH_UP` old; an older one is a closed worker's, found by a watch catching
    /// up after a stop, and is logged only (#128).
    #[test]
    fn a_gone_worker_with_no_task_not_done_is_an_item_only_for_a_post_under_an_hour_old() {
        let f = Fixture::new();
        // qa-8 and qa-9 worked on the board and are gone from Rex.
        f.post("qa-8", "done");
        f.post("qa-9", "done");
        f.post_at("dev-2", "@qa-9 one more thing", 10_000);
        let log = f.drain_at(10_000 + CATCH_UP - 1);
        assert_eq!(log.len(), 1, "{log:?}");
        assert!(
            log[0].starts_with(
                "could not deliver 1 post(s) to qa-9: Rex has no agent named qa-9; told the \
                 owner in "
            ),
            "{log:?}"
        );
        assert_eq!(f.items().len(), 1);
        f.post_at("dev-2", "@qa-8 one more thing", 10_000);
        assert_eq!(
            f.drain_at(10_000 + CATCH_UP),
            [
                "could not deliver 1 post(s) to qa-8: Rex has no agent named qa-8, a worker with \
                 no task not done and no post to it in the last hour; no item for the owner"
            ]
        );
        assert_eq!(f.items().len(), 1);
    }

    /// An old post to a closed worker opens no failure episode, so a new post to it that
    /// fails is still told.
    #[test]
    fn an_old_post_to_a_closed_worker_opens_no_episode_so_a_new_one_is_still_told() {
        let f = Fixture::new();
        f.post("qa-9", "done");
        f.post_at("dev-2", "@qa-9 an old one", 10_000);
        let log = f.drain_at(10_000 + CATCH_UP);
        assert_eq!(log.len(), 1, "{log:?}");
        assert!(log[0].ends_with("; no item for the owner"), "{log:?}");
        assert!(f.items().is_empty());
        // Inside `EPISODE_EXPIRES` of the old failure: an episode it opened would still be
        // open, and this failure would be logged as told already.
        let fresh = 10_000 + CATCH_UP + 60;
        f.post_at("dev-2", "@qa-9 a new one", fresh);
        let log = f.drain_at(fresh + START_GRACE);
        assert_eq!(log.len(), 1, "{log:?}");
        assert!(log[0].contains("; told the owner in "), "{log:?}");
        assert_eq!(f.items().len(), 1);
    }

    /// A send to a closed worker is the owner's item when any of its posts is under
    /// `CATCH_UP` old, though an older one rides with it.
    #[test]
    fn a_send_with_one_post_under_an_hour_old_is_an_item_though_another_is_older() {
        let f = Fixture::new();
        f.post("qa-9", "done");
        f.post_at("dev-2", "@qa-9 an old one", 10_000);
        f.post_at("dev-2", "@qa-9 a newer one", 10_001);
        let log = f.drain_at(10_000 + CATCH_UP);
        assert_eq!(log.len(), 1, "{log:?}");
        assert!(
            log[0].starts_with(
                "could not deliver 2 post(s) to qa-9: Rex has no agent named qa-9; told the \
                 owner in "
            ),
            "{log:?}"
        );
        assert_eq!(f.items().len(), 1);
    }

    /// A worker Rex lists whose send fails is the owner's item however old the post: only a
    /// worker gone from Rex can be a closed one.
    #[test]
    fn a_listed_worker_whose_send_fails_is_an_item_however_old_the_post() {
        let f = Fixture::new();
        let asks = Some("approve Bash: rm notes.txt");
        f.asking(&[("dev-1", "idle", None), ("qa-1", "blocked", asks)]);
        f.post_at("dev-2", "@qa-1 an old one", 10_000);
        let log = f.drain_at(10_000 + CATCH_UP);
        assert_eq!(log.len(), 1, "{log:?}");
        assert!(
            log[0].starts_with(
                "could not deliver 1 post(s) to qa-1: at a permission prompt (approve Bash: rm \
                 notes.txt); told the owner in "
            ),
            "{log:?}"
        );
        assert_eq!(f.items().len(), 1);
    }

    /// A gone assignee of a task not done is the owner's item however old the post, with how
    /// to clear it.
    #[test]
    fn a_gone_assignee_of_a_task_not_done_is_an_item_however_old_the_post() {
        let f = Fixture::new();
        f.agents(&["dev-2"]);
        f.post_at("cat-lead", "status?", 10_000);
        let log = f.drain_at(10_000 + 24 * CATCH_UP);
        assert_eq!(log.len(), 1, "{log:?}");
        assert!(log[0].contains("; told the owner in "), "{log:?}");
        let items = f.items();
        assert_eq!(items.len(), 1, "{items:?}");
        assert!(
            items[0].contains(
                "dev-1: Rex has no agent named dev-1; if it was closed: tower task unassign 1, \
                 or set the next worker"
            ),
            "{items:?}"
        );
    }

    /// The case of #133: the lead posts a brief, then starts the worker, which Rex lists a
    /// round later. Neither a name no worker has had (qa-7) nor the task's assignee (dev-1)
    /// is a failure meanwhile: no item for the owner, no reply to the lead, and each gets
    /// the brief once Rex lists it.
    #[test]
    fn a_worker_rex_lists_a_round_after_its_brief_gets_it_with_no_item_or_reply() {
        let f = Fixture::new();
        f.agents(&["dev-2", "qa-1"]);
        f.post_at("cat-lead", "@qa-7 you test what dev-1 builds", 1_000);
        assert_eq!(
            f.drain_at(1_002),
            [
                "1 post(s) for qa-7 wait: Rex has no agent named qa-7 yet; a worker may be \
                 starting",
                "1 post(s) for dev-1 wait: Rex has no agent named dev-1 yet; a worker may be \
                 starting",
                "1 post(s) wait for the next round",
            ]
        );
        assert!(f.prompts().is_empty(), "{:?}", f.prompts());
        f.agents(&["dev-1", "dev-2", "qa-1", "qa-7"]);
        assert_eq!(
            f.drain_at(1_007),
            [
                "delivered 1 post(s) to qa-7",
                "delivered 1 post(s) to dev-1"
            ]
        );
        assert!(f.drain_at(1_100).is_empty());
        assert!(f.items().is_empty(), "{:?}", f.items());
        let board = f.store().load().unwrap();
        let replies = (board.milestones[0].threads[0].messages.iter())
            .filter(|m| m.author == "system")
            .count();
        assert_eq!(replies, 0);
    }

    /// The board's cursor is shared, but a send held for a starting worker holds back only
    /// that worker: the other recipients of the same post, and of posts after it, are sent
    /// at once and recorded beyond the cursor, so they are never sent again.
    #[test]
    fn a_send_held_for_a_starting_worker_holds_back_no_other_worker() {
        let f = Fixture::new();
        f.post_at("dev-2", "@qa-7 @qa-1 the brief", 1_000);
        f.post_at("dev-2", "@qa-2 next", 1_001);
        assert_eq!(
            f.drain_at(1_002),
            [
                "1 post(s) for qa-7 wait: Rex has no agent named qa-7 yet; a worker may be \
                 starting",
                "delivered 1 post(s) to qa-1",
                "delivered 1 post(s) to qa-2",
                "1 post(s) wait for the next round",
            ]
        );
        assert_eq!(
            f.drain_at(1_007),
            [
                "1 post(s) for qa-7 wait: Rex has no agent named qa-7 yet; a worker may be \
                 starting",
                "1 post(s) wait for the next round",
            ]
        );
        f.agents(&["dev-1", "dev-2", "qa-1", "qa-2", "qa-7"]);
        assert_eq!(f.drain_at(1_012), ["delivered 1 post(s) to qa-7"]);
        assert!(f.drain_at(1_017).is_empty());
        let prompts = f.prompts();
        let to: Vec<&str> = prompts
            .iter()
            .map(|p| p.split('|').next().unwrap())
            .collect();
        assert_eq!(to, ["qa-1", "qa-2", "qa-7"], "{prompts:?}");
        assert!(
            prompts[2].ends_with("[T1 #1] dev-2: @qa-7 @qa-1 the brief"),
            "{prompts:?}"
        );
    }

    /// A worker that never starts is the owner's item once the oldest post to it is
    /// `START_GRACE` old, not before; a newer post to it does not push the grace out.
    #[test]
    fn a_worker_that_never_starts_is_told_once_its_oldest_post_is_a_grace_old() {
        let f = Fixture::new();
        f.agents(&["dev-2", "qa-1"]);
        f.post_at("cat-lead", "status?", 1_000);
        assert_eq!(
            f.drain_at(1_000 + START_GRACE - 1),
            [
                "1 post(s) for dev-1 wait: Rex has no agent named dev-1 yet; a worker may be \
                 starting",
                "1 post(s) wait for the next round",
            ]
        );
        assert!(f.items().is_empty(), "{:?}", f.items());
        f.post_at("cat-lead", "and this", 1_030);
        let log = f.drain_at(1_000 + START_GRACE);
        assert_eq!(log.len(), 1, "{log:?}");
        assert!(
            log[0].starts_with(
                "could not deliver 2 post(s) to dev-1: Rex has no agent named dev-1; told the \
                 owner in "
            ),
            "{log:?}"
        );
        assert_eq!(f.items().len(), 1, "{:?}", f.items());
    }

    /// A name no worker has had is its poster's to fix only once the grace has passed: until
    /// then it may be a worker starting.
    #[test]
    fn a_name_no_worker_has_had_is_told_to_the_poster_only_after_the_grace() {
        let f = Fixture::new();
        f.post_at("dev-2", "@qa-7 are you there?", 1_000);
        assert_eq!(
            f.drain_at(1_000 + START_GRACE - 1),
            [
                "1 post(s) for qa-7 wait: Rex has no agent named qa-7 yet; a worker may be \
                 starting",
                "1 post(s) wait for the next round",
            ]
        );
        assert_eq!(
            f.drain_at(1_000 + START_GRACE),
            [
                "could not deliver 1 post(s) to qa-7: Rex has no agent named qa-7, a name no \
                 worker on the board has had; no item for the owner",
                "told dev-2 in T1 of the name(s) no worker has had",
            ]
        );
        assert!(f.items().is_empty(), "{:?}", f.items());
    }

    /// A post naming two names no worker has had, one of them in an older post too, gets one
    /// reply naming both, a grace after the post: the older post's reply names only its own.
    #[test]
    fn a_post_naming_two_names_no_worker_has_had_gets_one_reply_naming_both() {
        let f = Fixture::new();
        f.post_at("dev-2", "@qa-x first", 1_000);
        f.post_at("dev-2", "@qa-x @qa-y second", 1_030);
        assert_eq!(
            f.drain_at(1_060),
            [
                "1 post(s) for qa-x wait until each is a grace old, so each author is told of \
                 every name in a post at once",
                "could not deliver 1 post(s) to qa-x: Rex has no agent named qa-x, a name no \
                 worker on the board has had; no item for the owner",
                "1 post(s) for qa-y wait: Rex has no agent named qa-y yet; a worker may be \
                 starting",
                "1 post(s) wait for the next round",
                "told dev-2 in T1 of the name(s) no worker has had",
            ]
        );
        let replies = f.replies();
        assert_eq!(replies.len(), 1, "{replies:?}");
        assert!(
            replies[0].starts_with("@dev-2 no worker is named `@qa-x`, so"),
            "{replies:?}"
        );
        f.drain_at(1_090);
        let replies = f.replies();
        assert_eq!(replies.len(), 2, "{replies:?}");
        assert!(
            replies[1].starts_with("@dev-2 no worker is named `@qa-x` or `@qa-y`, so"),
            "{replies:?}"
        );
        assert_eq!(f.drain_at(1_120), ["delivered 1 post(s) to dev-2"]);
        assert!(f.drain_at(1_150).is_empty());
        assert_eq!(f.replies().len(), 2);
        assert!(f.items().is_empty(), "{:?}", f.items());
    }

    /// A stream of posts each naming a new name and the last one's puts off no post's reply:
    /// each post gets one, naming every name in it, a grace after the post.
    #[test]
    fn a_stream_of_new_names_puts_off_no_posts_one_reply() {
        let f = Fixture::new();
        f.post_at("dev-2", "@qa-x a", 1_000);
        f.post_at("dev-2", "@qa-x @qa-y b", 1_030);
        f.post_at("dev-2", "@qa-y @qa-z c", 1_060);
        let told = [
            "@dev-2 no worker is named `@qa-x`, so",
            "@dev-2 no worker is named `@qa-x` or `@qa-y`, so",
            "@dev-2 no worker is named `@qa-y` or `@qa-z`, so",
        ];
        for (n, at) in [1_060, 1_090, 1_120].into_iter().enumerate() {
            f.drain_at(at);
            let replies = f.replies();
            assert_eq!(replies.len(), n + 1, "at {at}: {replies:?}");
            assert!(replies[n].starts_with(told[n]), "at {at}: {replies:?}");
        }
        f.drain_at(1_150);
        f.drain_at(1_180);
        assert_eq!(f.replies().len(), 3, "{:?}", f.replies());
    }

    /// senior-69's case on PR #139: posts whose names no worker has had overlap three ways,
    /// and each is told once, a grace after it, naming every such name in it.
    #[test]
    fn posts_whose_names_no_worker_has_had_overlap_three_ways_are_each_told_once() {
        let f = Fixture::new();
        f.post_at("dev-2", "@qa-x @qa-y a", 1_000);
        f.post_at("dev-2", "@qa-y @qa-z q", 1_030);
        f.post_at("dev-2", "@qa-x @qa-y p", 1_035);
        let told = [
            (1_060, "@dev-2 no worker is named `@qa-x` or `@qa-y`, so"),
            (1_090, "@dev-2 no worker is named `@qa-y` or `@qa-z`, so"),
            (1_095, "@dev-2 no worker is named `@qa-x` or `@qa-y`, so"),
        ];
        for (n, (at, reply)) in told.into_iter().enumerate() {
            f.drain_at(at);
            let replies = f.replies();
            assert_eq!(replies.len(), n + 1, "at {at}: {replies:?}");
            assert!(replies[n].starts_with(reply), "at {at}: {replies:?}");
        }
        f.drain_at(1_150);
        f.drain_at(1_180);
        assert_eq!(f.replies().len(), 3, "{:?}", f.replies());
    }

    /// Only a name no worker has had is judged one post at a time: a known worker that is
    /// gone is judged whole once its oldest post is a grace old, the owner's item as before,
    /// though a newer post to it is under a grace.
    #[test]
    fn a_gone_known_worker_is_judged_whole_though_a_post_is_under_its_grace() {
        let f = Fixture::new();
        f.post("qa-9", "done");
        f.post_at("dev-2", "@qa-9 old", 1_000);
        f.post_at("dev-2", "@qa-9 new", 1_030);
        let log = f.drain_at(1_060);
        assert_eq!(log.len(), 1, "{log:?}");
        assert!(
            log[0].starts_with(
                "could not deliver 2 post(s) to qa-9: Rex has no agent named qa-9; told the \
                 owner in "
            ),
            "{log:?}"
        );
        assert_eq!(f.items().len(), 1, "{:?}", f.items());
    }

    /// A worker named a grace before Rex lists it, and briefed since, still gets the brief:
    /// the older post is judged at its grace, the brief waits for its own.
    #[test]
    fn a_name_listed_after_its_first_post_was_judged_still_gets_the_newer_ones() {
        let f = Fixture::new();
        f.post_at("dev-2", "@qa-7 are you there?", 1_000);
        f.post_at("dev-2", "@qa-7 your brief", 1_050);
        let log = f.drain_at(1_060);
        assert!(
            log.contains(
                &"could not deliver 1 post(s) to qa-7: Rex has no agent named qa-7, a name no \
                  worker on the board has had; no item for the owner"
                    .to_string()
            ),
            "{log:?}"
        );
        f.agents(&["dev-1", "dev-2", "qa-1", "qa-2", "qa-7"]);
        assert_eq!(
            f.drain_at(1_065),
            [
                "delivered 1 post(s) to qa-7",
                "delivered 1 post(s) to dev-2"
            ]
        );
        let prompts = f.prompts();
        let brief = (prompts.iter()).find(|p| p.starts_with("qa-7|"));
        assert!(
            brief.is_some_and(|p| p.ends_with("[T1 #1] dev-2: @qa-7 your brief")),
            "{prompts:?}"
        );
        assert!(f.items().is_empty(), "{:?}", f.items());
    }

    /// Names no worker on the board has had (an example, a misspelt
    /// worker) are no item for the owner; the post's author is told on its thread, once, and
    /// that reply reaches it like any post.
    #[test]
    fn a_name_no_worker_has_had_tells_the_author_not_the_owner() {
        let f = Fixture::new();
        f.post(
            "dev-2",
            "write @name for a worker, as in @media; @qa-1 please check",
        );
        let log = f.drain();
        assert_eq!(
            log,
            [
                "could not deliver 1 post(s) to name: Rex has no agent named name, a name no \
                 worker on the board has had; no item for the owner",
                "could not deliver 1 post(s) to media: Rex has no agent named media, a \
                 name no worker on the board has had; no item for the owner",
                "delivered 1 post(s) to qa-1",
                "told dev-2 in T1 of the name(s) no worker has had",
            ]
        );
        assert!(f.items().is_empty(), "{:?}", f.items());
        let reply = "@dev-2 no worker is named `@name` or `@media`, so your post reached no \
                     one by that name: Rex has no such agent and no worker on this board has \
                     had the name. If you meant a worker, check the name; if you were quoting, \
                     put it in backticks.";
        let board = f.store().load().unwrap();
        let last = board.milestones[0].threads[0]
            .messages
            .last()
            .unwrap()
            .clone();
        assert_eq!(
            (last.author.as_str(), last.text.as_str()),
            ("system", reply)
        );
        // The reply reaches dev-2 next round, once, and starts nothing more.
        assert_eq!(f.drain(), ["delivered 1 post(s) to dev-2"]);
        let prompts = f.prompts();
        assert!(prompts.last().unwrap().starts_with("dev-2|"), "{prompts:?}");
        assert!(prompts.last().unwrap().contains(reply), "{prompts:?}");
        assert!(f.drain().is_empty());
        assert!(f.items().is_empty(), "{:?}", f.items());
    }

    /// A lead misspelling a worker is told on the board, where its stream reads it;
    /// the owner writing a name no worker has had is told in the inbox, for awareness.
    #[test]
    fn a_lead_or_the_owner_naming_no_worker_is_told_on_the_thread() {
        let f = Fixture::new();
        f.post("cat-lead", "@qa-11 please test");
        let log = f.drain();
        assert!(
            log.contains(&"delivered 1 post(s) to dev-1".to_string()),
            "{log:?}"
        );
        assert!(
            log.contains(&"told cat-lead in T1 of the name(s) no worker has had".to_string()),
            "{log:?}"
        );
        assert!(f.items().is_empty(), "{:?}", f.items());
        // The lead is sent nothing: its board waiter brings it the reply.
        assert!(f.drain().is_empty());
        assert!(
            !f.prompts().iter().any(|p| p.starts_with("cat-lead|")),
            "{:?}",
            f.prompts()
        );
        f.post("manager", "@nobdy is this right?");
        f.drain();
        let items = f.items();
        assert_eq!(items.len(), 1, "{items:?}");
        assert!(
            items[0].starts_with("@manager no worker is named `@nobdy`, so"),
            "{items:?}"
        );
    }

    /// The reply quotes one name, two with "or", and at most `UNKNOWN_NAMES_MAX`,
    /// then how many more, so it always fits a board message.
    #[test]
    fn a_reply_quotes_its_names_and_caps_the_list() {
        let one = unknown_text("dev-2", &["name".to_string()], "Rex");
        assert!(
            one.starts_with("@dev-2 no worker is named `@name`, so"),
            "{one}"
        );
        let names: Vec<String> = (1..=12).map(|i| format!("n{i}")).collect();
        let many = unknown_text("dev-2", &names, "Rex");
        let quoted = many.matches("`@n").count();
        assert_eq!(quoted, UNKNOWN_NAMES_MAX, "{many}");
        assert!(many.contains("`@n9`, `@n10` or 2 more, so"), "{many}");
        assert!(!many.contains("`@n11`"), "{many}");
        let spaced = unknown_text("Catalogue Lead", &["x".to_string()], "Rex");
        assert!(
            spaced.starts_with("Catalogue Lead: no worker is named"),
            "{spaced}"
        );
        // Two other boards' leads: each with the board to post on.
        let two = lead_text(&[lead(2, "Shop", "shop-lead"), lead(3, "Pay", "pay-lead")]);
        assert_eq!(
            two,
            format!(
                "{OTHER_LEAD}`@shop-lead` or `@pay-lead`: post on each one's board instead, R2 \
                 for `@shop-lead` (`tower thread new shop-lead`), R3 for `@pay-lead` (`tower \
                 thread new pay-lead`), or `tower post` to a thread there."
            )
        );
        // A session with a space is no mention, and is quoted so the command works as typed.
        let spaced = lead_text(&[lead(2, "Shop", "Shop Lead")]);
        assert_eq!(
            spaced,
            format!(
                "{OTHER_LEAD}`Shop Lead`: post on its board, R2, instead (`tower thread new \
                 \"Shop Lead\"`, or `tower post` to a thread there)."
            )
        );
    }

    /// The fixture's board, R1, and a second one, R2, whose lead is `shop-lead`, listed by
    /// Rex like any session.
    fn with_shop_lead() -> Fixture {
        let f = Fixture::new();
        let mut store = f.store();
        let m = store.add_milestone("Shop", "goal", None).unwrap();
        store.lead_milestone(m, "Shop", "shop-lead", None).unwrap();
        f.agents(&["dev-1", "dev-2", "qa-1", "shop-lead"]);
        f
    }

    /// The lead of another board hears only its own board: a post naming it here is sent to
    /// no one, even with Rex listing its session, and its author is told on the thread, once,
    /// which board to post on; the reply reaches the author, and the owner gets no item
    /// (#145). A mention of the board's own lead stays silent.
    #[test]
    fn a_mention_of_another_boards_lead_tells_the_author_where_to_post() {
        let f = with_shop_lead();
        f.post("dev-2", "@shop-lead can the API take a cart id?");
        assert_eq!(
            f.drain(),
            [
                "1 post(s) name shop-lead, the lead of R2, who hears only its own board; no \
                 item for the owner",
                "told dev-2 in T1 of the lead(s) of another board it named",
            ]
        );
        let reply = "@dev-2 a lead hears only its own board, so your post did not reach \
                     `@shop-lead`: post on its board, R2, instead (`tower thread new shop-lead`, \
                     or `tower post` to a thread there).";
        assert_eq!(f.replies(), [reply]);
        assert!(f.items().is_empty(), "{:?}", f.items());
        assert_eq!(f.drain(), ["delivered 1 post(s) to dev-2"]);
        let prompts = f.prompts();
        assert_eq!(prompts.len(), 1, "{prompts:?}");
        assert!(prompts[0].starts_with("dev-2|"), "{prompts:?}");
        assert!(prompts[0].contains(reply), "{prompts:?}");
        assert!(f.drain().is_empty());
        assert_eq!(f.replies().len(), 1);
        f.post("dev-2", "@cat-lead done");
        assert!(f.drain().is_empty());
        assert_eq!(f.replies().len(), 1);
        assert!(f.items().is_empty(), "{:?}", f.items());
    }

    /// A post naming another board's lead and a name no worker has had gets one reply naming
    /// both, a grace after the post, as a post naming two such names does (#135).
    #[test]
    fn a_post_naming_another_boards_lead_and_an_unknown_name_gets_one_reply() {
        let f = with_shop_lead();
        f.post_at("dev-2", "@shop-lead and @qa-x, see this", 1_000);
        assert_eq!(
            f.drain_at(1_030),
            [
                "1 post(s) naming shop-lead, the lead of R2, wait until each is a grace old, \
                 so each author is told of every name in a post at once",
                "1 post(s) for qa-x wait: Rex has no agent named qa-x yet; a worker may be \
                 starting",
                "1 post(s) wait for the next round",
            ]
        );
        assert!(f.replies().is_empty(), "{:?}", f.replies());
        let log = f.drain_at(1_060);
        assert!(
            log.contains(
                &"told dev-2 in T1 of the name(s) no worker has had and the lead(s) of another \
                  board it named"
                    .to_string()
            ),
            "{log:?}"
        );
        let both = "@dev-2 no worker is named `@qa-x`, so your post reached no one by that \
                    name: Rex has no such agent and no worker on this board has had the name. If \
                    you meant a worker, check the name; if you were quoting, put it in \
                    backticks. A lead hears only its own board, so your post did not reach \
                    `@shop-lead`: post on its board, R2, instead (`tower thread new \
                    shop-lead`, or `tower post` to a thread there).";
        assert_eq!(f.replies(), [both]);
        assert_eq!(f.drain_at(1_090), ["delivered 1 post(s) to dev-2"]);
        assert!(f.drain_at(1_120).is_empty());
        assert_eq!(f.replies().len(), 1);
        assert!(f.items().is_empty(), "{:?}", f.items());
    }

    /// #184: a lead on the board from before the rule, named with a space, cannot be
    /// mentioned whole: `@Catalogue Lead` reads as a mention of "Catalogue". Its author is
    /// told that it named the board's lead cut short, that the post reached the lead anyway
    /// and what to mention it by, not that no worker has the name; the reply reaches the
    /// author, once, with no item for the owner. A worker of that name still gets its posts.
    #[test]
    fn a_mention_cut_short_of_the_boards_own_lead_tells_the_author_how_to_mention_it() {
        let f = Fixture::new();
        f.store()
            .exec_sql("UPDATE lead SET name = 'Catalogue Lead' WHERE home_repo = 1");
        f.post("dev-2", "@Catalogue Lead commit the design");
        let log = f.drain();
        assert!(
            log.contains(&"told dev-2 in T1 of its lead's name cut short".to_string()),
            "{log:?}"
        );
        let reply = "@dev-2 a mention reads only part of the name of `Catalogue Lead`, the lead \
                     of this board (R1), so `@catalogue` named no one. Your post reached the \
                     lead all the same: a lead reads every post on its own board. Mention it as \
                     `@cat-lead`.";
        assert_eq!(f.replies(), [reply]);
        assert_eq!(f.drain(), ["delivered 1 post(s) to dev-2"]);
        let prompts = f.prompts();
        assert!(prompts.last().unwrap().starts_with("dev-2|"), "{prompts:?}");
        assert!(prompts.last().unwrap().contains(reply), "{prompts:?}");
        assert!(f.drain().is_empty());
        // Its session cut short too: nothing mentions it until it is renamed.
        f.store()
            .exec_sql("UPDATE lead SET session = 'Catalogue Desk' WHERE home_repo = 1");
        f.post("dev-2", "@Catalogue Desk and again");
        f.drain();
        let replies = f.replies();
        assert_eq!(replies.len(), 2, "{replies:?}");
        assert_eq!(
            replies[1],
            "@dev-2 a mention reads only part of the name of `Catalogue Lead`, the lead of \
             this board (R1), so `@catalogue` named no one. Your post reached the lead all the \
             same: a lead reads every post on its own board. It cannot be mentioned until it is \
             renamed."
        );
        assert_eq!(f.drain(), ["delivered 1 post(s) to dev-2"]);
        // A worker named as the lead's first word is a worker: it gets the post, no reply.
        f.agents(&["dev-1", "dev-2", "catalogue"]);
        f.post("dev-2", "@Catalogue you take the shelf");
        assert_eq!(f.drain(), ["delivered 1 post(s) to catalogue"]);
        assert_eq!(f.replies().len(), 2);
        assert!(f.items().is_empty(), "{:?}", f.items());
    }

    /// #184: the same mention cut short of another board's lead is told as a mention of
    /// that lead is (#145): which board to post on.
    #[test]
    fn a_mention_cut_short_of_another_boards_lead_tells_the_author_where_to_post() {
        let f = with_shop_lead();
        f.store().exec_sql(
            "UPDATE lead SET name = 'Shop Lead', session = 'Shop Lead' WHERE home_repo = 2",
        );
        f.post("dev-2", "@Shop Lead can the API take a cart id?");
        let log = f.drain();
        assert!(
            log.contains(&"told dev-2 in T1 of the lead(s) of another board it named".to_string()),
            "{log:?}"
        );
        assert_eq!(
            f.replies(),
            [
                "@dev-2 a lead hears only its own board, so your post did not reach `Shop Lead`: \
              post on its board, R2, instead (`tower thread new \"Shop Lead\"`, or `tower \
              post` to a thread there)."
            ]
        );
        assert_eq!(f.drain(), ["delivered 1 post(s) to dev-2"]);
        assert!(f.items().is_empty(), "{:?}", f.items());
    }

    /// One reply holds all three kinds, each a sentence: the names no worker has had, the
    /// board's own lead cut short, the other boards' leads; and it is a reply to its author
    /// (`replied_to`) whichever it starts with.
    #[test]
    fn one_reply_tells_of_unknown_names_a_lead_cut_short_and_other_leads() {
        let cut = "mention reads only part of the name of `Some Lead`, the lead of this board \
                   (R1), so `@some` named no one. Your post reached the lead all the same: a \
                   lead reads every post on its own board. Mention it as `@some-lead`.";
        let other = "lead hears only its own board, so your post did not reach `@shop-lead`: \
                     post on its board, R2, instead (`tower thread new shop-lead`, or `tower \
                     post` to a thread there).";
        let mut told = Told {
            post: 0,
            names: Vec::new(),
            cut: vec![("some".to_string(), lead(1, "Some Lead", "some-lead"))],
            leads: Vec::new(),
        };
        let only = reply_text("dev-2", &told, "Rex");
        assert_eq!(only, format!("@dev-2 a {cut}"));
        assert_eq!(replied_to(&only), Some("dev-2"));
        told.leads.push(lead(2, "Shop", "shop-lead"));
        assert_eq!(
            reply_text("dev-2", &told, "Rex"),
            format!("@dev-2 a {cut} A {other}")
        );
        told.names.push("qa-x".to_string());
        assert_eq!(
            reply_text("dev-2", &told, "Rex"),
            format!(
                "{} A {cut} A {other}",
                unknown_text("dev-2", &["qa-x".to_string()], "Rex")
            )
        );
        // What a mention reads of a lead's name or session, ignoring case, and nothing of a
        // lead a post can mention whole.
        let some = lead(1, "Some Lead", "some-lead");
        assert!(some.cut_short("some") && some.cut_short("SOME"));
        assert!(!some.cut_short("some-lead") && !some.cut_short("lead"));
        assert!(!lead(2, "Shop", "shop-lead").cut_short("shop"));
        // Only its session cut short: the session is the name that was cut, and the lead's
        // name, which a post can mention whole, is what to mention it by.
        let told = Told {
            post: 0,
            names: Vec::new(),
            cut: vec![("cat".to_string(), lead(1, "Catalogue", "Cat Desk"))],
            leads: Vec::new(),
        };
        assert_eq!(
            reply_text("dev-2", &told, "Rex"),
            "@dev-2 a mention reads only part of the name of `Cat Desk`, the session of \
             `Catalogue`, the lead of this board (R1), so `@cat` named no one. Your post \
             reached the lead all the same: a lead reads every post on its own board. Mention \
             it as `@Catalogue`."
        );
    }

    /// The reply is advice to its author; when the author is closed before
    /// it goes, the failure is logged and raises no item for the owner.
    #[test]
    fn a_reply_to_an_author_gone_meanwhile_is_logged_not_an_item() {
        let f = Fixture::new();
        f.post("dev-2", "write @name for a worker");
        f.drain();
        assert!(f.items().is_empty(), "{:?}", f.items());
        // dev-2 is closed before the next round carries the reply to it.
        f.agents(&["dev-1", "qa-1"]);
        let log = f.drain();
        assert_eq!(
            log,
            [
                "could not deliver tower's reply to dev-2: Rex has no agent named dev-2; \
                 logged only"
            ]
        );
        assert!(f.items().is_empty(), "{:?}", f.items());
        // dev-2's own posts still raise the owner's item when it is gone: it was a worker.
        f.post("cat-lead", "@dev-2 one more thing");
        let log = f.drain();
        assert!(
            log.iter()
                .any(|l| l.contains("to dev-2") && l.ends_with("told the owner in T1")),
            "{log:?}"
        );
        assert_eq!(f.items().len(), 1);
    }

    /// A lead taken off the board (`tower lead remove`) is no worker the board knew,
    /// though it posted there: a mention of it is its author's to fix, not the owner's.
    #[test]
    fn a_mention_of_a_removed_lead_tells_the_author_not_the_owner() {
        let f = Fixture::new();
        // The lead posted, so its session is a post's author on the board.
        f.post("cat-lead", "status: handing over");
        f.drain();
        let repo = f.store().load().unwrap().repos[0].id;
        let mut store = f.store();
        store.remove_lead(repo, "done: retired").unwrap();
        // The repo's next lead: posts on its board are delivered again.
        (store.add_lead(crate::board::RepoOf::Repo(repo), "Next", "next-lead", None)).unwrap();
        f.post("dev-2", "@cat-lead are you still there?");
        let log = f.drain();
        assert!(f.items().is_empty(), "{:?}", f.items());
        assert!(
            log.iter()
                .any(|l| l == "told dev-2 in T1 of the name(s) no worker has had"),
            "{log:?}"
        );
        // A worker the board knew that is gone still raises the owner's item.
        f.agents(&["dev-2", "qa-1"]);
        f.post("dev-2", "@dev-1 one more thing");
        f.drain();
        assert_eq!(f.items().len(), 1, "{:?}", f.items());
    }

    #[test]
    fn tower_replies_only_on_an_open_thread() {
        let f = Fixture::new();
        let mut store = f.store();
        assert!(store.tower_reply(ThreadId(1), "@dev-1 x", 5).unwrap());
        store
            .resolve_thread(ThreadId(1), "cat-lead", "done: shipped")
            .unwrap();
        assert!(!store.tower_reply(ThreadId(1), "@dev-1 y", 6).unwrap());
        assert!(!store.tower_reply(ThreadId(99), "@dev-1 z", 7).unwrap());
    }

    #[test]
    fn a_hung_relay_is_stopped_at_its_own_limit_unsure_and_the_rest_waits_a_round() {
        let mut f = Fixture::new();
        // The relay hangs on the first send until released, which never comes in this round.
        // The round's 1 s budget only stops the next send starting: the hung one has its own
        // 2 s limit and is stopped there, long before the hold (TEST_WAIT) would end. The
        // fixture's first drain ran the fakes already, so no first-run stall is in this
        // round: half of TEST_WAIT is room for any load.
        f.deliver.budget = Duration::from_secs(1);
        f.deliver.send_limit = Duration::from_secs(2);
        f.touch("hold", "");
        f.post("dev-1", "@qa-1 @qa-2 look");
        let began = Instant::now();
        let log = f.drain();
        let took = began.elapsed();
        assert!(
            took >= Duration::from_secs(2),
            "the budget cut the send short: {took:?}"
        );
        assert!(
            took < TEST_WAIT / 2,
            "the send outlived its limit: {took:?}"
        );
        assert!(
            !f.dir.path().join("ended").exists(),
            "the round waited for the hung relay"
        );
        assert!(
            log[0].starts_with("sent 1 post(s) to qa-1, not confirmed (the relay did not finish"),
            "{log:?}"
        );
        assert_eq!(log[1], "1 post(s) wait for the next round");
        assert_eq!(log.len(), 2, "{log:?}");
        // The relay answers again: qa-2 gets it, and qa-1 not a second time, even with a new
        // post in the same round.
        std::fs::remove_file(f.dir.path().join("hold")).unwrap();
        f.post("dev-1", "status: new");
        let log = f.drain();
        assert_eq!(log, ["delivered 1 post(s) to qa-2"]);
        assert!(
            f.prompts().iter().all(|p| p.starts_with("qa-2|")),
            "{:?}",
            f.prompts()
        );
        assert!(f.drain().is_empty());
    }

    #[test]
    fn a_send_started_late_in_the_budget_is_never_cut_short() {
        let mut f = Fixture::new();
        // Each relay takes 1.5 s and the round's budget is 2 s: qa-2's send starts with about
        // 0.5 s of it left and runs its whole 1.5 s. Bounded by what was left of the budget,
        // it would be stopped, unsure, and its post lost.
        f.deliver.budget = Duration::from_secs(2);
        f.touch("slow", "1.5");
        f.post("dev-1", "@qa-1 @qa-2 look");
        let mut log = f.drain();
        // On a loaded machine qa-2's send may not start this round: then it goes next round.
        if log
            .last()
            .is_some_and(|l| l == "1 post(s) wait for the next round")
        {
            log.pop();
            log.extend(f.drain());
        }
        assert_eq!(
            log,
            ["delivered 1 post(s) to qa-1", "delivered 1 post(s) to qa-2"]
        );
        assert_eq!(f.prompts().len(), 2, "{:?}", f.prompts());
    }

    #[test]
    fn a_stop_sends_nothing_more_and_loses_nothing() {
        let f = Fixture::new();
        f.post("dev-1", "@qa-1 look");
        f.deliver.stop.store(true, Ordering::Relaxed);
        assert_eq!(f.drain(), ["1 post(s) wait for the next round"]);
        assert!(f.prompts().is_empty());
        // The restarted watch delivers it.
        f.deliver.stop.store(false, Ordering::Relaxed);
        assert_eq!(f.drain(), ["delivered 1 post(s) to qa-1"]);
    }

    #[test]
    fn workers_wait_while_rex_cannot_be_read_said_once() {
        let f = Fixture::new();
        f.touch("fail-session.list", "down");
        f.post("dev-1", "@qa-1 look");
        let log = f.drain();
        assert_eq!(
            log[0],
            "rex api call session.list exited 1: down; posts for workers wait until Rex answers"
        );
        assert_eq!(log[1], "1 post(s) wait for the next round");
        assert_eq!(
            f.drain(),
            ["1 post(s) wait for the next round"],
            "said twice"
        );
        assert!(f.items().is_empty(), "Rex down is no failed send");
        std::fs::remove_file(f.dir.path().join("fail-session.list")).unwrap();
        assert_eq!(f.drain(), ["delivered 1 post(s) to qa-1"]);
    }

    #[test]
    fn an_episode_older_than_an_hour_is_told_again() {
        let f = Fixture::new();
        // ghost-1 worked on this board and is gone from Rex (the owner is told).
        f.post("ghost-1", "status: done here");
        f.drain_at(500);
        // Each post a grace old when it is drained, so it is judged at once.
        let post = |text: &str, drained: i64| f.post_at("dev-1", text, drained - START_GRACE);
        post("@ghost-1 one", 1_000);
        assert!(f.drain_at(1_000)[0].ends_with("told the owner in T1"));
        post("@ghost-1 two", 1_000 + EPISODE_EXPIRES - 1);
        let log = f.drain_at(1_000 + EPISODE_EXPIRES - 1);
        assert!(log[0].ends_with("(the owner was told already)"), "{log:?}");
        post("@ghost-1 three", 1_000 + EPISODE_EXPIRES);
        assert!(f.drain_at(1_000 + EPISODE_EXPIRES)[0].ends_with("told the owner in T1"));
        assert_eq!(f.items().len(), 2);
    }

    #[test]
    fn a_round_failing_on_two_boards_posts_each_item_on_its_own_board() {
        let f = Fixture::new();
        // Both worked on the board and are gone from Rex (the owner is told).
        f.post("ghost-1", "status: done here");
        f.post("ghost-2", "status: done here");
        f.drain();
        let mut store = f.store();
        let m2 = store.add_milestone("Other", "goal", None).unwrap();
        store
            .lead_milestone(m2, "Other", "other-lead", None)
            .unwrap();
        let (t2, _) =
            (store.open_thread(&BoardOf::Milestone(m2), "dev-2", None, "q", "@ghost-2 hi"))
                .unwrap();
        f.post("dev-1", "@ghost-1 look");
        let log = f.drain();
        assert!(
            log.iter()
                .any(|l| l.contains("to ghost-1") && l.ends_with("told the owner in T1")),
            "{log:?}"
        );
        assert!(
            log.iter().any(
                |l| l.contains("to ghost-2") && l.ends_with(&format!("told the owner in {t2}"))
            ),
            "{log:?}"
        );
        let board = f.store().load().unwrap();
        let items: Vec<(ThreadId, &str)> = (board.inbox.awareness.iter())
            .map(|a| (a.thread, a.message.text.as_str()))
            .collect();
        assert_eq!(items.len(), 2, "{items:?}");
        assert!(
            items
                .iter()
                .any(|(t, i)| *t == ThreadId(1) && i.contains("ghost-1") && !i.contains("ghost-2")),
            "{items:?}"
        );
        assert!(
            items
                .iter()
                .any(|(t, i)| *t == t2 && i.contains("ghost-2") && !i.contains("ghost-1")),
            "{items:?}"
        );
    }

    /// The provider refuses the relay's own run for each of `names`, saying `error`, as on
    /// 2026-11-25 (the error invented): the relay sends nothing.
    fn outage(f: &Fixture, names: &[&str], error: &str) {
        for name in names {
            f.touch(&format!("relay-error-{name}"), error);
        }
    }

    const OVERLOADED: &str = "The service is overloaded; try again shortly.";

    #[test]
    fn one_error_stopping_workers_on_two_boards_is_one_item_naming_each() {
        let f = Fixture::new();
        // The first failure is on R1, so the item is in its thread.
        f.post("dev-1", "@qa-1 look");
        let mut store = f.store();
        let m2 = store.add_milestone("Other", "goal", None).unwrap();
        store
            .lead_milestone(m2, "Other", "other-lead", None)
            .unwrap();
        (store.open_thread(&BoardOf::Milestone(m2), "dev-2", None, "q", "@qa-2 hi")).unwrap();
        outage(&f, &["qa-1", "qa-2"], OVERLOADED);
        let log = f.drain();
        // Each is still its own failure, told in the one item on the first's board.
        for who in ["qa-1", "qa-2"] {
            assert!(
                log.iter().any(|l| l.starts_with(&format!(
                    "could not deliver 1 post(s) to {who}: \
                     the relay sent nothing; it said: {OVERLOADED:?}"
                )) && l.ends_with("told the owner in T1")),
                "{log:?}"
            );
        }
        // Today's rule, one item per board, gave two.
        let items = f.items();
        assert_eq!(items.len(), 1, "{items:?}");
        let item = &items[0];
        assert!(
            item.starts_with(&format!(
                "@manager could not deliver to 2 recipients, all on one error: the relay's run \
                 ended on \"{OVERLOADED}\". Their posts stay on the board:\n- qa-1 (R1)\n- qa-2 (R"
            )),
            "{item}"
        );
        assert!(!item.contains("qa-2 (R1)"), "{item}");
        // Their episodes are open: the same error next round tells no one again.
        f.post("dev-1", "@qa-1 again");
        assert!(
            f.drain()
                .iter()
                .any(|l| l.ends_with("(the owner was told already)"))
        );
        assert_eq!(f.items().len(), 1);
    }

    #[test]
    fn an_item_goes_in_the_thread_of_the_first_recipient_it_names() {
        let f = Fixture::new();
        outage(&f, &["qa-1", "qa-2"], OVERLOADED);
        // Round one: `qa-1` (R1) fails alone; its item is in T1.
        f.post("dev-1", "@qa-1 look");
        f.drain();
        assert_eq!(f.items().len(), 1);
        // Round two: `qa-1` again, its episode open, and `qa-2` on R2, on the same error.
        f.post("dev-1", "@qa-1 again");
        let mut store = f.store();
        let m2 = store.add_milestone("Other", "goal", None).unwrap();
        store
            .lead_milestone(m2, "Other", "other-lead", None)
            .unwrap();
        let (t2, _) =
            (store.open_thread(&BoardOf::Milestone(m2), "dev-2", None, "q", "@qa-2 hi")).unwrap();
        let log = f.drain();
        assert!(
            log.iter()
                .any(|l| l.contains("to qa-2") && l.ends_with(&format!("told the owner in {t2}"))),
            "{log:?}"
        );
        // Only `qa-2` opened, so its item names it alone and is in its own thread, as one
        // item per board put it. Taking the thread of the group's first, `qa-1`, put it in T1.
        let board = f.store().load().unwrap();
        let items: Vec<(ThreadId, &str)> = (board.inbox.awareness.iter())
            .map(|a| (a.thread, a.message.text.as_str()))
            .collect();
        assert_eq!(items.len(), 2, "{items:?}");
        let newest = (items.iter()).find(|(_, i)| i.contains("qa-2")).unwrap();
        assert_eq!(
            *newest,
            (
                t2,
                format!(
                    "@manager could not deliver to qa-2: the relay sent nothing; it said: \
                     {OVERLOADED:?}. Its posts stay on the board."
                )
                .as_str()
            )
        );
    }

    #[test]
    fn a_failure_with_no_cause_or_another_error_beside_a_shared_one_keeps_its_boards_item() {
        let f = Fixture::new();
        outage(&f, &["qa-1", "qa-2"], OVERLOADED);
        outage(&f, &["qa-3"], "Rate limited until 10:00.");
        f.fail("dev-2", "No agent named 'dev-2' is reachable.");
        f.post("dev-1", "@qa-1 @qa-2 @qa-3 @dev-2 look");
        f.drain();
        let mut items = f.items();
        items.sort();
        // One item for the shared error; qa-3's own error and dev-2's refusal are the
        // board's item, as before. Grouping by board alone gave one item naming all four;
        // grouping by any cause would give qa-3 its own.
        assert_eq!(
            items,
            [
                format!(
                    "@manager could not deliver to 2 recipients, all on one error: the relay's \
                     run ended on \"{OVERLOADED}\". Their posts stay on the board:\n- qa-1 (R1)\n\
                     - qa-2 (R1)"
                ),
                "@manager could not deliver to 2 recipients; their posts stay on the board:\n\
                 - qa-3: the relay sent nothing; it said: \"Rate limited until 10:00.\"\n\
                 - dev-2: the relay could not send it: \"No agent named 'dev-2' is reachable.\""
                    .to_string(),
            ]
        );
    }

    #[test]
    fn one_item_names_only_the_recipients_newly_failing_and_fits_a_message() {
        let lines: Vec<String> = (0..40)
            .map(|i| format!("ghost-{i}: {}", "w".repeat(200)))
            .collect();
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let text = failure_text(&refs);
        assert!(text.chars().count() <= MAX_MESSAGE_CHARS, "{}", text.len());
        assert!(
            text.starts_with("@manager could not deliver to 40 recipients;"),
            "{text}"
        );
        assert!(text.ends_with(" more, in the watch's log"), "{text}");
        assert!(crate::board::check_message("message", &text).is_ok());
    }

    #[test]
    fn the_watchs_delivery_loop_holds_the_gate_through_each_round() {
        let f = Fixture::new();
        // The relay marks that the send began, then holds it until released.
        std::fs::write(f.dir.path().join("hold"), "").unwrap();
        f.post("dev-1", "@qa-1 look");
        let gate = f.deliver.gate();
        let lines = Mutex::new(Vec::new());
        /// Stops the loop when dropped, so a failed assertion ends the test, not hangs it.
        struct StopOnDrop<'a>(&'a AtomicBool);
        impl Drop for StopOnDrop<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        std::thread::scope(|s| {
            let _stop = StopOnDrop(&f.deliver.stop);
            let running = s.spawn(|| f.deliver.run(|l| lines.lock().unwrap().push(l.to_string())));
            let wait = |what: &str, done: &dyn Fn() -> bool| {
                let until = std::time::Instant::now() + TEST_WAIT;
                while !done() {
                    assert!(std::time::Instant::now() < until, "{what} never happened");
                    std::thread::sleep(Duration::from_millis(20));
                }
            };
            wait("the send", &|| f.dir.path().join("started").exists());
            assert!(gate.try_lock().is_err(), "a restart could exec mid-round");
            std::fs::write(f.dir.path().join("release"), "").unwrap();
            wait("the round's lines", &|| lines.lock().unwrap().len() == 2);
            drop(_stop);
            running.join().unwrap();
        });
        let lines = lines.into_inner().unwrap();
        assert!(lines[0].starts_with("relay to qa-1: exit 0, "), "{lines:?}");
        assert_eq!(lines[1], "delivered 1 post(s) to qa-1");
        assert!(gate.try_lock().is_ok());
    }

    #[test]
    fn a_drain_holds_the_gate_from_taking_posts_to_its_last_send() {
        let f = Fixture::new();
        // The relay marks that the send began, then holds it until released.
        std::fs::write(f.dir.path().join("hold"), "").unwrap();
        f.post("dev-1", "@qa-1 look");
        let gate = f.deliver.gate();
        std::thread::scope(|s| {
            let drain = s.spawn(|| f.drain());
            let started = f.dir.path().join("started");
            let until = std::time::Instant::now() + TEST_WAIT;
            while !started.exists() {
                assert!(std::time::Instant::now() < until, "the send never started");
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(gate.try_lock().is_err(), "a restart could exec mid-drain");
            std::fs::write(f.dir.path().join("release"), "").unwrap();
            let log = drain.join().unwrap();
            assert_eq!(log, ["delivered 1 post(s) to qa-1"]);
        });
        assert!(gate.try_lock().is_ok());
    }

    #[test]
    fn a_failure_on_a_resolved_thread_is_posted_in_a_new_thread_on_the_same_board() {
        let f = Fixture::new();
        // ghost-1 worked on the board and is gone from Rex (the owner is told).
        f.post("ghost-1", "status: done here");
        f.drain();
        f.store()
            .resolve_thread(ThreadId(1), "dev-1", "done: merged, @ghost-1 FYI")
            .unwrap();
        assert!(f.drain()[0].contains("told the owner in T2"));
        let t = f.store().thread(ThreadId(2)).unwrap();
        assert_eq!(
            (t.title.as_str(), t.task),
            ("Delivery failed", Some(TaskId(1)))
        );
        assert_eq!(f.items().len(), 1);
    }
}
