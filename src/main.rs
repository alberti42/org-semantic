//! org-semantic — semantic search over a tree of org-mode notes.
//!
//! Prototype.  Commands:
//!
//!   org-semantic index  <vault> [--lexical|--both] [--full|--rehash]
//!                           [--config FILE]   (languages and folding live there)
//!   org-semantic search  <vault> <query> [k] [--lexical]  ranked by meaning, or
//!                                                          by words with --lexical
//!   org-semantic chunks <vault> <path-substring>  show chunking, no embedding
//!   org-semantic tokens <vault> [limit]           token-length distribution
//!   org-semantic bench  <vault> [n] [config]      embedding throughput
//!
//! The index lives in `<vault>/.org-semantic/`: a JSON chunk table and a flat
//! little-endian f32 array of embeddings.  There is no ANN index and no
//! database — a vault of a thousand notes is a few megabytes of vectors, and a
//! brute-force dot product over that is exact and takes under a millisecond.

mod doctor;
mod serve;

use anyhow::{anyhow, Context, Result};
use fastembed::{EmbeddingModel, TextEmbedding, TextInitOptions};
use fasttext::FastText;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Instant;

/// Take a lock, recovering rather than propagating a panic.
///
/// A poisoned mutex means some other thread panicked while holding it. On a
/// one-shot command that is academic; in a resident server it is the difference
/// between one failed request and a process that answers nothing ever again —
/// every later `search` would fail on the poison rather than on anything wrong
/// with it. Recovering is the lesser of the two, and it is a deliberate choice
/// rather than an `unwrap` nobody thought about.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A failure a caller is expected to *act* on rather than merely display.
///
/// `serve` hands every application error back as JSON-RPC `-32000` with an
/// English sentence, which leaves a client no way to tell "your settings drifted,
/// offer a reindex" from "you mistyped the vault path" except by matching prose.
/// This is the label that makes them distinguishable, borrowed from LSP, which
/// puts exactly this in the error's `data` member.
///
/// `Display` is the message and nothing else, so the sentence a human reads is
/// unchanged and only `serve` looks at `kind`.  Errors without one of these are
/// the ordinary kind: show them, there is nothing to decide.
///
/// The kinds are a closed list, and each is a public interface the moment an
/// editor branches on it:
///
/// | kind | carries |
/// |---|---|
/// | `config-drift` | `target`, `changed` (setting names), `remedy` |
/// | `index-layout` | `target`, `found`, `expected`, `remedy` |
/// | `no-index` | `target`, `remedy` |
/// | `index-corrupt` | `target`, `chunks`, `vectors`, `remedy` |
/// | `unknown-model` | `known` |
/// | `ambiguous-model` | `built` |
///
/// `remedy` is the machine form — `"index"` or `"reindex-full"` — so a client
/// never has to read the sentence to know which call to offer.
#[derive(Debug, Serialize)]
struct Fault {
    kind: &'static str,
    #[serde(skip)]
    message: String,
    /// Whatever this kind promises to carry, flattened alongside `kind`.
    #[serde(flatten)]
    data: serde_json::Value,
}

impl Fault {
    /// The JSON-RPC code this goes out under.
    ///
    /// One kind earns its own: a cancelled run is not a failure of the request
    /// but the answer to one, and LSP already has a number for that. Everything
    /// else is an application error, told apart by `kind` rather than by code.
    fn code(&self) -> i32 {
        match self.kind {
            "cancelled" => -32800,
            _ => -32000,
        }
    }
}

impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Fault {}

/// Build a labelled error.  The message is what everyone sees; the rest is for
/// whoever asked over a wire.
fn fault(kind: &'static str, data: serde_json::Value, message: String) -> anyhow::Error {
    anyhow!(Fault { kind, message, data })
}

/// Something that went wrong in a way the run survived.
///
/// Shaped after LSP's `Diagnostic` — `kind` is its `code`, `path` and `line` its
/// position — but delivered differently: these arise from a request the client
/// is already waiting on, so they ride the reply rather than an unsolicited
/// notification.
///
/// No severity field.  Every one of these is a warning, and an enum with one
/// inhabitant is a taxonomy pretending to be data; add it when a second severity
/// actually exists.
///
/// The kinds are the client's contract, and they are listed in the warnings
/// table of `docs/manual.org`.  Deliberately not copied here: this comment was
/// the third copy of that list and the one nobody diffed, so it still named a
/// warning about a cached policy long after the cache was removed and had never
/// named two that exist.  `every_warning_kind_is_in_the_manual` reads this file
/// for `Remark::new` and holds the manual against it, in both directions.
#[derive(Serialize, Debug)]
struct Remark {
    kind: &'static str,
    /// Which index this belongs to, stamped by whoever knows — `None` for the
    /// ones raised before either index is touched.
    #[serde(skip_serializing_if = "Option::is_none")]
    target: Option<&'static str>,
    /// Vault-relative, as `Chunk::path` is, so a client can address it the same
    /// way it addresses a hit.
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    line: Option<usize>,
    message: String,
}

impl Remark {
    fn new(kind: &'static str, message: String) -> Self {
        Remark { kind, target: None, path: None, line: None, message }
    }

    fn at(mut self, path: impl Into<String>) -> Self {
        self.path = Some(path.into());
        self
    }

    fn on_line(mut self, line: usize) -> Self {
        self.line = Some(line);
        self
    }

    /// As the CLI shows it: indented under the run's own report, positioned when
    /// there is a position to give.
    fn printed(&self) -> String {
        match (&self.path, self.line) {
            (Some(p), Some(l)) => format!("  {p}:{l}: {}", self.message),
            (Some(p), None) => format!("  {p}: {}", self.message),
            _ => format!("  {}", self.message),
        }
    }
}

/// Past this many of one kind, the rest are counted rather than carried.  An
/// editor calls `index` on every save, and a vault with four hundred unreadable
/// notes should not ship four hundred remarks each time.
const REMARK_CAP: usize = 50;

/// One completed unit of work, as it happens.
///
/// Raw counts only.  Rate, percentage and eta are display decisions and belong
/// to whoever is doing the displaying — the CLI derives them in `printed()`, a
/// client derives whatever it likes, and neither is imposed on the other.
///
/// There is no `begin`/`end` pair.  An `index` that fails answers with an error
/// and would skip its `end`, leaving a client holding a token forever, so the
/// contract has no bookkeeping to get wrong instead: **one report per completed
/// unit; a change of `target` or `phase` ends the previous run of reports; the
/// response — result or error — ends the last.**
#[derive(Serialize)]
struct Progress {
    /// Constant today.  Present so the envelope is LSP's, not so it varies.
    kind: &'static str,
    /// Which index this belongs to.  A literal at every site, because
    /// `cmd_index` is semantic-only and `cmd_index_lexical` lexical-only —
    /// unlike `Remark::target`, which `serve` stamps afterwards, a notification
    /// is already on the wire by then.  Without it a client watching `chunk`
    /// sees the count reach the file total, reset, and climb again, since the
    /// two indexes chunk the same notes separately.
    target: &'static str,
    phase: &'static str,
    /// What `done` and `total` count — "files", "chunks".  Carried rather than
    /// left implicit because the phases count different things, so the numbers
    /// are comparable only within one `(target, phase)` pair and a client
    /// should not have to learn that from prose.
    unit: &'static str,
    done: usize,
    /// Absent when the work cannot be counted, which is what a download is.
    #[serde(skip_serializing_if = "Option::is_none")]
    total: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tokens: Option<usize>,
    #[serde(rename = "ofTokens", skip_serializing_if = "Option::is_none")]
    of_tokens: Option<usize>,
    /// How large this work is when that is known but not countable.
    /// Deliberately **not** `total`: `total` is a denominator `done` climbs
    /// towards, and a bar frozen at nought for four minutes reads as a hang.
    /// This is a fact to state beside a spinner — "about 470 MB".
    #[serde(skip_serializing_if = "Option::is_none")]
    bytes: Option<u64>,
    /// Seconds into *this phase*.  Not reconstructible by a client, whose clock
    /// starts when it sent the request — which includes the scan.  Named as
    /// `IndexReport.secs` is.
    secs: f64,
    /// The last report of its phase, so a client can close a spinner without
    /// comparing `done` to `total`, and a send-rate floor knows what never to
    /// drop.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    last: bool,
}

impl Progress {
    fn new(
        target: &'static str,
        phase: &'static str,
        unit: &'static str,
        done: usize,
        secs: f64,
    ) -> Self {
        Progress {
            kind: "report",
            target,
            phase,
            unit,
            done,
            total: None,
            tokens: None,
            of_tokens: None,
            bytes: None,
            secs,
            last: false,
        }
    }

    fn of(mut self, total: usize) -> Self {
        self.total = Some(total);
        self
    }

    fn tokens(mut self, done: usize, total: usize) -> Self {
        self.tokens = Some(done);
        self.of_tokens = Some(total);
        self
    }

    /// A size, when one could be had.  Not knowing is a supported answer: the
    /// download is announced either way, and a client shows a spinner with or
    /// without a figure beside it.
    fn maybe_sized(mut self, bytes: Option<u64>) -> Self {
        self.bytes = bytes;
        self
    }

    fn last(mut self) -> Self {
        self.last = true;
        self
    }

    /// As the CLI draws it, in place.
    ///
    /// Built from the fields that are *present*, never from a match on `phase`:
    /// a phase carrying token counts gets a rate and an estimate and one that
    /// does not gets neither, so this never has to learn which phases exist.
    fn printed(&self) -> String {
        use std::fmt::Write as _;
        let el = self.secs.max(1e-3);
        let mut s = format!("  {} ", self.phase);
        match self.total {
            Some(t) => {
                let _ =
                    write!(s, "{}/{t} {} · {:.0}/s", self.done, self.unit, self.done as f64 / el);
            }
            // Indeterminate: say how big, if that is known, and nothing else.
            None => match self.bytes {
                Some(b) => {
                    let _ = write!(s, "· {}", human_bytes(b));
                }
                None => s.push('…'),
            },
        }
        if let (Some(got), Some(all)) = (self.tokens, self.of_tokens) {
            let tps = (got as f64 / el).max(1.0);
            let _ = write!(s, " · {:.1}k tok/s · eta {:.0}s", tps / 1e3, (all - got) as f64 / tps);
        }
        // Erases the tail of a longer previous line.
        s.push_str("   ");
        s
    }
}

/// Somebody watching the work happen.  `FnMut` rather than `Fn` so a transport
/// can keep its own state — when it last wrote, whether the far end is still
/// there — as plain captured locals instead of cells.
/// `Send`, because an index runs on a worker thread and reports from there.
type Watcher = Box<dyn FnMut(&Progress) + Send>;

/// Where a run's prose goes, and what it hands back as data.
///
/// Two writers rather than one because the CLI has always had two: the running
/// report on stdout, warnings on stderr.  `serve` sinks both and reads `remarks`
/// instead — its stdout *is* the JSON-RPC transport, and its stderr is a pipe
/// nobody has correlated with a request, so a warning written there is a warning
/// lost.
struct Journal {
    /// The running report.  Written through directly by the indexers, which is
    /// why it stays public rather than hiding behind a method.
    ///
    /// `Send`, like `Watcher`: `serve` runs an index on a worker thread and the
    /// journal goes with it.  Every writer used here — `sink`, `stdout`,
    /// `stderr` — already is.
    out: Box<dyn Write + Send>,
    warn: Box<dyn Write + Send>,
    /// Whether `warn` is a terminal, which decides whether anything may be
    /// drawn *in place*.  A bar redrawn with `\r` is a live report on a tty and
    /// a hundred near-identical lines in a redirected log.
    tty: bool,
    remarks: Vec<Remark>,
    /// Per kind, including what the cap dropped.
    counts: std::collections::HashMap<&'static str, usize>,
    /// Where a completed unit of work goes for a caller that wants it as data
    /// rather than as a bar.  `None` on the CLI, where the bar is the whole
    /// story; `serve` installs one that writes a `$/progress` notification.
    ///
    /// Named apart from the `progress` method on purpose — `j.watch = …` beside
    /// `j.progress(&p)` reads as two different things, which they are.
    watch: Option<Watcher>,
}

/// Stopping a run that is already under way.
///
/// **One of these per run, and that is the whole design.** It was a process-wide
/// `AtomicBool` while only one run could exist; the moment vaults index
/// concurrently, a global flag means `$/cancelRequest` for one vault silently
/// stops the others. Owning the flag per run makes that impossible rather than
/// merely unlikely, and it retires the `rearm` step with it — a fresh `Cancel`
/// starts unset, so there is no stale request to clear and no window in which
/// clearing it would discard a cancellation already asked for.
///
/// Before that it was a `SIGINT` handler, for a reason that has since expired:
/// `serve()` used to sit inside `index` for the whole of it and read nothing
/// until it answered, so a cancellation sent over the pipe arrived after the
/// thing it cancelled. The index runs on a worker now and the loop reads
/// throughout, so the protocol's own message arrives while there is still
/// something to stop — and it carries the **id**.
///
/// Ctrl-C therefore means what it means everywhere else: end the process. That
/// is also the honest answer for a model download, which has no unit boundaries
/// to check a flag between and so was never really interruptible anyway.
#[derive(Default)]
struct Cancel(std::sync::atomic::AtomicBool);

impl Cancel {
    fn request(&self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Give up if the caller has asked this run to stop.
    ///
    /// Called between units of work and never inside one, so an abandoned run
    /// leaves the previous index exactly as it was: every check sits before a
    /// note is read or a batch embedded, and none of them is anywhere near
    /// `save_index` or tantivy's commit.
    fn check(&self) -> Result<()> {
        if self.0.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(fault(
                "cancelled",
                serde_json::json!({}),
                "the run was cancelled before it finished".into(),
            ));
        }
        Ok(())
    }
}

/// A size as someone would say it aloud.  Decimal units, because that is what a
/// download is quoted in, and one place to get the rounding right — `917_000 /
/// 1_000_000` is zero, which is how this was first written.
fn human_bytes(n: u64) -> String {
    match n {
        n if n >= 1_000_000_000 => format!("{:.1} GB", n as f64 / 1e9),
        n if n >= 1_000_000 => format!("{} MB", n / 1_000_000),
        _ => format!("{} kB", n / 1_000),
    }
}

/// How a first run explains the wait it is about to impose.
///
/// BESIDES says what the number leaves out, and exists because the two callers
/// download different shapes of thing. The language classifier is one file, so
/// its size is the whole of it. An embedding model is weights *plus* a tokenizer
/// and three small configs, which `download_size` cannot count — they are named
/// nowhere in fastembed's metadata, only in its loader — so quoting the weights
/// alone as though it were the total would be a figure that is quietly short.
/// It is short by little for a WordPiece tokenizer (0.7 MB) and by 17 MB for a
/// multilingual one, which is a quarter of a minute on a slow line.
///
/// Naming the shortfall rather than measuring it is deliberate: measuring would
/// mean writing fastembed's four filenames down here, and this whole path exists
/// to follow fastembed's choices instead of restating them.
fn fetching_now(what: &str, size: Option<u64>, besides: &str) -> String {
    match size {
        Some(n) => format!(
            "{what} ({}{besides}) is not cached; fetching it before this run can start",
            human_bytes(n)
        ),
        // Nothing is claimed about the composition either, when the size itself
        // could not be had.
        None => format!("{what} is not cached; fetching it before this run can start"),
    }
}

/// Whether anything may draw on the terminal.
///
/// False under `serve`, where stderr is a pipe the editor owns and a
/// carriage-returned bar is at best noise nobody can correlate with a request;
/// false when redirected, where in-place drawing becomes a hundred near-identical
/// lines.  Read at each site rather than cached: it is two syscalls a run.
fn stderr_is_tty() -> bool {
    std::io::IsTerminal::is_terminal(&io::stderr())
}

impl Journal {
    fn cli() -> Self {
        let mut j = Journal::with(Box::new(io::stdout()), Box::new(io::stderr()));
        j.tty = stderr_is_tty();
        j
    }

    /// For `serve`, and for every test: says nothing, keeps everything.
    fn quiet() -> Self {
        Journal::with(Box::new(io::sink()), Box::new(io::sink()))
    }

    fn with(out: Box<dyn Write + Send>, warn: Box<dyn Write + Send>) -> Self {
        Journal {
            out,
            warn,
            tty: false,
            remarks: Vec::new(),
            counts: Default::default(),
            watch: None,
        }
    }

    /// A unit of work finished.  Drawn in place for a terminal, handed on to
    /// whoever is watching — the two are the same event, so they cannot drift.
    ///
    /// How *often* to draw or send is not decided here: the terminal wants
    /// every one, and a transport that writes into a pipe it cannot drain has
    /// its own reasons, which belong to that transport.
    fn progress(&mut self, p: &Progress) {
        if self.tty {
            let _ = write!(self.warn, "\r{}", p.printed());
            let _ = self.warn.flush();
        }
        if let Some(w) = &mut self.watch {
            w(p);
        }
    }

    /// Close a phase's line on the terminal, so the next thing printed does not
    /// land on it.  Nothing to send: `Progress::last` already said so.
    fn progress_done(&mut self) {
        if self.tty {
            let _ = writeln!(self.warn);
        }
    }

    /// Print it and record it, so the terminal reads as it always did and a
    /// client gets the same thing as data.
    ///
    /// The erase-line prefix is what keeps a remark from landing on top of a
    /// half-drawn progress bar: the two share `warn`, and the lexical chunking
    /// pass raises remarks from inside the loop that draws it.  Guarded by
    /// `tty`, or the escape bytes would end up in a log file.
    fn remark(&mut self, r: Remark) {
        let clear = if self.tty { "\r\x1b[2K" } else { "" };
        let _ = writeln!(self.warn, "{clear}{}", r.printed());
        self.record(r);
    }

    /// Record without printing, for the few places where the CLI would rather
    /// show a summary than one line per occurrence.
    fn record(&mut self, r: Remark) {
        let seen = self.counts.entry(r.kind).or_insert(0);
        *seen += 1;
        if *seen <= REMARK_CAP {
            self.remarks.push(r);
        }
    }

    /// Replay another journal's remarks into this one.
    ///
    /// For work done speculatively: chunk into a scratch journal, and say what
    /// it found only once you know the work is being kept.  Printing is deferred
    /// with it, so a discarded pass is silent on the terminal too.
    fn absorb(&mut self, other: Journal) {
        for r in other.remarks {
            self.remark(r);
        }
    }

    /// Take the list, with one entry per kind the cap truncated.  Called once,
    /// where the remarks leave the process.
    fn drain(&mut self) -> Vec<Remark> {
        let mut out = std::mem::take(&mut self.remarks);
        for (kind, n) in std::mem::take(&mut self.counts) {
            if n > REMARK_CAP {
                out.push(Remark::new(
                    "truncated",
                    format!("{} more `{kind}` not listed", n - REMARK_CAP),
                ));
            }
        }
        out
    }
}

/// An embedding model, with the prefixes it was trained to see.
///
/// The prefixes are part of choosing a model, not a detail: BGE prefixes only
/// the query, E5 prefixes both sides, and using one model's convention with
/// another costs retrieval quality **silently** — no error, no warning, just
/// worse answers.  That is why this is a curated table rather than a pass-through
/// to all 40 of fastembed's models: an entry here is a claim that its prefixes
/// have been checked.  Adding one is four lines.
struct Model {
    /// What `--model` accepts and the manifest records.
    name: &'static str,
    which: EmbeddingModel,
    dim: usize,
    /// Prepended when embedding a query.
    query: &'static str,
    /// Prepended when embedding an indexed passage.
    passage: &'static str,
    /// Languages it was trained on, for `--model list`.
    about: &'static str,
}

/// BGE's query prefix, shared by the whole v1.5 English family.
const BGE_QUERY: &str = "Represent this sentence for searching relevant passages: ";

// Laid out as a table on purpose: the columns are what make a missing or
// mismatched prefix visible at a glance, and that is the mistake this list
// exists to prevent.  rustfmt would give each field its own line and lose it.
#[rustfmt::skip]
const MODELS: &[Model] = &[
    Model { name: "bge-small-en", which: EmbeddingModel::BGESmallENV15, dim: 384,
            query: BGE_QUERY, passage: "", about: "English" },
    Model { name: "bge-base-en", which: EmbeddingModel::BGEBaseENV15, dim: 768,
            query: BGE_QUERY, passage: "", about: "English" },
    Model { name: "bge-large-en", which: EmbeddingModel::BGELargeENV15, dim: 1024,
            query: BGE_QUERY, passage: "", about: "English" },
    // E5 is asymmetric: both sides carry a prefix, and omitting the passage one
    // is the quiet mistake this table exists to prevent.
    Model { name: "e5-small", which: EmbeddingModel::MultilingualE5Small, dim: 384,
            query: "query: ", passage: "passage: ", about: "100 languages" },
    Model { name: "e5-base", which: EmbeddingModel::MultilingualE5Base, dim: 768,
            query: "query: ", passage: "passage: ", about: "100 languages" },
    Model { name: "e5-large", which: EmbeddingModel::MultilingualE5Large, dim: 1024,
            query: "query: ", passage: "passage: ", about: "100 languages" },
];

const USAGE: &str = "\
usage: org-semantic <command> <vault> [options]

Two indexes are built and searched separately: a semantic one, which finds
notes by meaning, and a lexical one, which finds them by word.

  index  <vault> [--full|--rehash] [--model NAME]
         Build the semantic index.  Minutes, and downloads a model once.
  index  <vault> --lexical|--both [--full|--rehash]
         Build the word index (seconds), or --both in one run.
         Incremental by default; --full rebuilds, --rehash re-reads every note.

  search <vault> <query> [k] [--per-file N] [--merge-by-section] [--model NAME]
         [--json]
         Rank by meaning: describe what you are after, not its words.
         k bounds the notes shown (default 8); --per-file bounds how many
         passages any one of them may contribute (default 3).  Keeping a
         year of meetings in one meetings.org?  Raise --per-file.
         A section too long for one passage answers as several, each with
         its own lines; --merge-by-section folds those back into one hit.
  search <vault> <query> [k] --lexical [--any] [--json]
         Rank by word (BM25, over a per-language stemmed index).  Every
         term must match; --any matches notes carrying any of them.
         Phrases, AND/OR/NOT and parentheses follow tantivy's query
         syntax.  A query may carry predicates:
           tag:x  dir:x  todo:x  lang:x, and any of them negated with a
           leading -   (both rankings honour all four)

  chunks <vault> <path-substring> [--lexical] [--config FILE] [--model NAME]
         A dry run of `index`: how notes would be split, and what a
         different --config would do, without building anything.

  tokens <vault> [limit] [--model NAME]     token lengths, and what would truncate

  doctor <vault> [--json]                   what the vault has, and what is wrong

  models [vault]                            embedding models, and which are built

  serve                                     JSON-RPC 2.0 over stdio, for an editor

  bench  <vault> [n] [config]               embedding throughput on a slice

  --version                                 the version of this binary

Three files hold configuration, all optional, all read from beside your notes:

  .org-semantic-config.json   how the vault is indexed: which languages it is
                              written in, whether accents are folded, which
                              subtrees are skipped, how large a passage may
                              get, what happens to src and example blocks.
                              Without it the defaults apply.  Copy
                              config.example.json and edit it.  Changing it
                              needs --full.
  .org-semantic-ignore        whole files and folders to leave out, one rule
                              per line, read as a subset of .gitignore.
                              Changing it re-embeds nothing.
  .org-semantic-vault.json    where the notes are, if not beside the index.

The first two are also read from beside the index directory, and that copy
takes precedence, so a shared folder can be indexed under your own settings.

The .org-semantic/ directory holds only cache: the two indexes, generated from
your notes.  Indexing writes it again.

Each model keeps its own semantic index, so several can be built side by side;
`models <vault>` shows which are.";

const DEFAULT_MODEL: &str = "bge-small-en";

fn model_named(name: &str) -> Result<&'static Model> {
    MODELS.iter().find(|m| m.name.eq_ignore_ascii_case(name)).ok_or_else(|| {
        let known: Vec<&str> = MODELS.iter().map(|m| m.name).collect();
        fault(
            "unknown-model",
            serde_json::json!({ "known": known }),
            format!("unknown model `{name}`; known: {}", known.join(", ")),
        )
    })
}

const STATE_DIR: &str = ".org-semantic";

/// How much of a result list any one note may occupy.
///
/// Two caps rather than one because the two vault shapes fail in opposite
/// directions.  With a note per file, one note matching in five places would
/// spend the whole list on itself, so passages per file must be bounded.  With
/// a year of meetings in a single `meetings.org`, *every* hit comes from one
/// file, and a bound that tight returns three passages however many matched —
/// so it has to be raisable, and the file count has to be a separate number
/// rather than the only one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Limits {
    /// How many distinct notes may appear.
    files: usize,
    /// How many passages any one note may contribute.
    per_file: usize,
}

/// Chosen for a vault of one note per file, which is what most org vaults are.
/// `PER_FILE` is what someone keeping large files raises.
const DEFAULT_FILES: usize = 8;
const DEFAULT_PER_FILE: usize = 3;

impl Default for Limits {
    fn default() -> Self {
        Limits { files: DEFAULT_FILES, per_file: DEFAULT_PER_FILE }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct Chunk {
    /// Relative to the vault root.  Relative rather than absolute so the index
    /// survives the vault being moved or renamed, and so `dir:` predicates are
    /// expressible without knowing where the vault lives.
    path: String,
    /// The `:ID:` of the nearest enclosing node, when it has one — this is what
    /// lets Emacs jump through `org-id` rather than by file position.
    id: Option<String>,
    /// Heading path, e.g. "Note title > Section > Subsection".
    heading: String,
    /// Where the owning heading starts: 1-based, in the real file, and the
    /// address a client jumps to.  The line counter advances over lines the
    /// parser drops, so a collapsed source block shifts nothing.
    ///
    /// Named in full because `line` was read as "the line of the hit" — which
    /// it never was.  Every passage of one section reports the same value.
    heading_line: usize,
    /// The raw-file lines this passage was built from, inclusive.
    ///
    /// Wider than the text: a `#+begin_src` collapsed to `[src bash]` still
    /// spans its whole block, so reading the file over this range shows the code
    /// itself.  Consecutive passages of one section overlap by a paragraph,
    /// because `carry_over` restarts each piece with its predecessor's last one.
    #[serde(default)]
    start_line: usize,
    #[serde(default)]
    end_line: usize,
    /// Effective org tags: `#+filetags:` plus every ancestor heading's tags plus
    /// its own.  Org inherits tags down the outline, so a chunk under
    /// `* Project :work:` carries `work` whether or not its own heading says so.
    #[serde(default)]
    tags: Vec<String>,
    /// TODO keyword of the nearest enclosing heading, if it has one.
    #[serde(default)]
    todo: Option<String>,
    /// Priority cookie (`[#A]`) of the nearest enclosing heading.
    #[serde(default)]
    priority: Option<char>,
    /// Language code in effect here, from a `# ltex: language=de-DE` comment or
    /// the configured default.
    lang: String,
    /// FNV over what was embedded, `chunk_key(heading, text)`.
    ///
    /// The identity of a passage now that the text itself is not written down:
    /// it is what the per-passage vector reuse matches on. Eight bytes where the
    /// text averaged 624 characters. There is nothing left to confirm a hit
    /// against, so a 64-bit collision would attach the wrong vector — about
    /// 1e-14 over a corpus this size, and the same risk the manifest's per-file
    /// hashes have always carried.
    #[serde(default)]
    hash: u64,
    /// The passage as it was indexed — placeholders in place of block bodies,
    /// drawers and keywords gone.
    ///
    /// **Never written to disk.** It exists while a note is being indexed,
    /// because it has to be embedded and handed to tantivy, and is empty on
    /// anything read back: a result's text is read from the file over
    /// `start_line..=end_line`, which is both smaller and *truer* — the code a
    /// `[src bash]` stands for is in the file.
    #[serde(skip)]
    text: String,
    /// The heading as it was *embedded*, when that is not the whole path — set
    /// only where `fit_heading` had to cut one down.
    ///
    /// Never stored, and never shown: `heading` stays the full outline path, so
    /// a result still says where it is and an editor still jumps there. This is
    /// only what the model was given, computed once here so the budget and the
    /// embedding cannot disagree about it.
    #[serde(skip)]
    embed_heading: Option<String>,
}

// ---------------------------------------------------------------- collecting

/// The file that says what to leave out of the index.
///
/// It sits at the notes root, and not in the state directory. The state
/// directory holds derived data, and losing it must cost one `index --full` and
/// nothing more. A lost exclusion list has no loud failure: the next run
/// indexes more notes and reports success. Git keeps `.gitignore` in the work
/// tree for the same reason, and this follows that shape.
const IGNORE_FILE: &str = ".org-semantic-ignore";

/// Which of a user file's two homes holds it: the vault directory, else the
/// notes.
///
/// The vault directory wins outright, and nothing is merged.  That is what lets
/// somebody index a shared folder their own way -- their settings stay out of
/// the shared tree -- and a merge would make the effective file one that exists
/// nowhere on disk.
///
/// The two are the same directory unless the vault says its notes are
/// elsewhere, so the ordinary case is one file and no precedence at all.
fn user_file(vault: &Path, notes: &Path, name: &str) -> Option<PathBuf> {
    let private = vault.join(name);
    if private.exists() {
        return Some(private);
    }
    let shared = notes.join(name);
    shared.exists().then_some(shared)
}

/// Which list a rule joins.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RuleGroup {
    Both,
    Semantic,
    Lexical,
}

/// One rule from the exclusion file.
///
/// The parser settles the two facts git's syntax reads off a line, so the
/// matcher does not work them out again for every path it tests.
#[derive(Clone, PartialEq, Eq, Debug)]
struct Rule {
    /// The path components, split on `/`, with no empty component.
    parts: Vec<String>,
    /// The line ended with `/`, so the rule names a directory and never a file.
    dir_only: bool,
    /// The rule matches from the notes root rather than at any depth.
    ///
    /// Git anchors a pattern that carries a `/` at the start or in the middle.
    /// A `/` at the end alone does not anchor it. So `archive/` matches a
    /// directory of that name anywhere, and `journal/2019/` matches one path.
    anchored: bool,
}

impl Rule {
    /// The rule as one string, in the one spelling that means what it means.
    ///
    /// Two spellings of the same rule must hash alike, so this is rebuilt from
    /// what the parser decided rather than kept as the line was typed.
    /// `journal/2019/` and `/journal/2019/` name one rule, and both come back
    /// as the second.
    fn canonical(&self) -> String {
        let lead = if self.anchored { "/" } else { "" };
        let tail = if self.dir_only { "/" } else { "" };
        format!("{lead}{}{tail}", self.parts.join("/"))
    }

    /// Does this rule exclude PARTS, a path's components below the notes root?
    ///
    /// IS_DIR decides whether a rule written with a trailing `/` applies. Every
    /// other rule matches a file and a directory alike, as git does it.
    fn matches(&self, parts: &[&str], is_dir: bool) -> bool {
        if self.dir_only && !is_dir {
            return false;
        }
        if self.anchored {
            match_parts(&self.parts, parts)
        } else {
            (0..parts.len()).any(|i| match_parts(&self.parts, &parts[i..]))
        }
    }
}

/// Match a rule's components against a path's, left to right.
///
/// `**` stands for zero or more whole components, so `journal/**` covers
/// everything below `journal` and `**/draft.org` finds that name at any depth.
fn match_parts(rule: &[String], path: &[&str]) -> bool {
    let Some((first, rest)) = rule.split_first() else { return path.is_empty() };
    if first.as_str() == "**" {
        return (0..=path.len()).any(|i| match_parts(rest, &path[i..]));
    }
    match path.split_first() {
        Some((head, tail)) if glob_component(first, head) => match_parts(rest, tail),
        _ => false,
    }
}

/// Does one path component match one rule component?
fn glob_component(pat: &str, name: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let n: Vec<char> = name.chars().collect();
    glob_at(&p, &n)
}

/// `*` covers any run of characters and `?` exactly one.
///
/// Neither crosses a `/`, because this is given one component at a time.
fn glob_at(p: &[char], n: &[char]) -> bool {
    let Some((c, rest)) = p.split_first() else { return n.is_empty() };
    match c {
        '*' => (0..=n.len()).any(|i| glob_at(rest, &n[i..])),
        '?' => !n.is_empty() && glob_at(rest, &n[1..]),
        _ => n.first() == Some(c) && glob_at(rest, &n[1..]),
    }
}

/// What each index leaves out, as read from `.org-semantic-ignore`.
///
/// Three lists, because the two indexes already differ in what they hold: a
/// `src` block's body is in the word index and not in the semantic one.
/// Excluding a whole directory from one side is the same idea one level up.
///
/// `both` exists so the common case stays short. Almost every rule applies to
/// both indexes, and writing each one twice would let the two lists drift apart
/// by accident.
#[derive(Default, Clone, Debug)]
struct Excludes {
    both: Vec<Rule>,
    semantic: Vec<Rule>,
    lexical: Vec<Rule>,
}

impl Excludes {
    /// Read the file at the notes root. An absent file excludes nothing.
    ///
    /// A file that is present and will not read is an error. This file is the
    /// user's own, like a policy named with `--config`, so a mistake in it must
    /// stop the command rather than quietly change what is indexed.
    fn read(vault: &Path, notes: &Path) -> Result<Excludes> {
        let Some(path) = user_file(vault, notes, IGNORE_FILE) else {
            return Ok(Excludes::default());
        };
        let text =
            fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        Excludes::parse(&text).with_context(|| format!("in {}", path.display()))
    }

    /// Parse the text of an exclusion file.
    ///
    /// Separate from `read` so a test needs no vault on disk.
    fn parse(text: &str) -> Result<Excludes> {
        let mut ex = Excludes::default();
        let mut group = RuleGroup::Both;
        for (i, raw) in text.lines().enumerate() {
            let no = i + 1;
            // Git strips trailing space and keeps leading space, so an indented
            // line names a file whose name begins with a space. Kept as git has
            // it, because this file is documented as a subset of that syntax and
            // one silent difference is worse than none.
            let line = raw.trim_end();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let trimmed = line.trim();
            if let Some(g) = group_label(trimmed) {
                group = g;
                continue;
            }
            // A whole line in brackets is a misspelt label far more often than
            // it is a character class of one letter. Refused here, ahead of the
            // character class below, so the message names the three labels
            // rather than a syntax nobody was reaching for.
            if label_shaped(trimmed) {
                return Err(anyhow!(
                    "line {no}: `{trimmed}` is not a group label; \
                     expected `[both]`, `[semantic]` or `[lexical]`"
                ));
            }
            if line.starts_with('!') {
                return Err(anyhow!(
                    "line {no}: `{line}` un-excludes a path, which is not supported yet; \
                     name the paths to exclude instead"
                ));
            }
            if line.contains('[') || line.contains('\\') {
                return Err(anyhow!(
                    "line {no}: `{line}` uses a character class or an escape, and this \
                     reads a subset of .gitignore that has neither"
                ));
            }
            ex.push(group, rule_of(line, no)?);
        }
        Ok(ex)
    }

    fn push(&mut self, group: RuleGroup, rule: Rule) {
        match group {
            RuleGroup::Both => self.both.push(rule),
            RuleGroup::Semantic => self.semantic.push(rule),
            RuleGroup::Lexical => self.lexical.push(rule),
        }
    }

    /// The rules one index goes by: the shared list, then that index's own.
    ///
    /// Order carries no meaning while un-excluding is unsupported, so this is a
    /// plain concatenation. Adding `!` later would make the order significant.
    fn rules(&self, target: Target) -> impl Iterator<Item = &Rule> {
        let own = match target {
            Target::Semantic => &self.semantic,
            Target::Lexical => &self.lexical,
        };
        self.both.iter().chain(own.iter())
    }

    /// How many rules the file holds, over all three groups.
    fn len(&self) -> usize {
        self.both.len() + self.semantic.len() + self.lexical.len()
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// What one index records about the rules it was built under.
    ///
    /// Zero when nothing is excluded, and that is load-bearing: a manifest
    /// written before this field existed reads as zero, which is the truth
    /// about it. So no index already on disk reports a change nobody made.
    fn hash(&self, target: Target) -> u64 {
        let mut joined = String::new();
        for r in self.rules(target) {
            joined.push_str(&r.canonical());
            joined.push('\n');
        }
        if joined.is_empty() {
            return 0;
        }
        content_hash(joined.as_bytes())
    }
}

/// The group a label names, or `None` when the line names none of the three.
///
/// Compared whole and in lower case, never by a first character: `[abc].org` is
/// a character class in the syntax this borrows from.
fn group_label(line: &str) -> Option<RuleGroup> {
    match line {
        "[both]" => Some(RuleGroup::Both),
        "[semantic]" => Some(RuleGroup::Semantic),
        "[lexical]" => Some(RuleGroup::Lexical),
        _ => None,
    }
}

/// Does the whole line look like a label, whatever it says inside?
///
/// This gives a misspelt label its own message. A line with anything after the
/// closing bracket is left to the character class refusal instead.
fn label_shaped(line: &str) -> bool {
    line.len() > 2
        && line.starts_with('[')
        && line.ends_with(']')
        && line[1..line.len() - 1].chars().all(|c| c.is_ascii_alphabetic())
}

/// Turn one line into a rule.
fn rule_of(line: &str, no: usize) -> Result<Rule> {
    let dir_only = line.ends_with('/');
    let body = line.strip_suffix('/').unwrap_or(line);
    // Git's anchoring rule, with the trailing slash already off: a separator
    // left anywhere means the rule starts at the notes root.
    let anchored = body.contains('/');
    let parts: Vec<String> = body.split('/').filter(|s| !s.is_empty()).map(str::to_owned).collect();
    if parts.is_empty() {
        return Err(anyhow!("line {no}: `{line}` names no path"));
    }
    Ok(Rule { parts, dir_only, anchored })
}

fn org_files(notes: &Path, dir: &Path, rules: &[&Rule], out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        // Hidden directories hold state and not notes. This tool's own is one.
        // Tested ahead of the rules, so no rule can put one back.
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        let ft = entry.file_type()?;
        if ft.is_dir() {
            // org-attach keeps binaries here, and there is nothing to embed.
            if name == "data" {
                continue;
            }
            // A directory the rules exclude is not descended into. That is what
            // keeps a large archive from being read on every run, and it is the
            // half of the matcher easiest to leave out.
            if excluded(notes, &path, rules, true) {
                continue;
            }
            org_files(notes, &path, rules, out)?;
        } else if ft.is_file() && path.extension().is_some_and(|e| e == "org") {
            if excluded(notes, &path, rules, false) {
                continue;
            }
            out.push(path);
        }
    }
    Ok(())
}

/// Does any rule exclude this path?
fn excluded(notes: &Path, path: &Path, rules: &[&Rule], is_dir: bool) -> bool {
    if rules.is_empty() {
        return false;
    }
    let rel = rel_path(notes, path);
    let parts: Vec<&str> = rel.split('/').filter(|s| !s.is_empty()).collect();
    rules.iter().any(|r| r.matches(&parts, is_dir))
}

/// The notes root, and every `.org` file under it in a stable order.
///
/// One function, because five commands need the same three steps and the walk
/// is about to gain a filter. A command that resolved the root and walked it
/// itself could miss that filter, and would then report on a set of notes the
/// index does not hold.
struct Walk {
    notes: PathBuf,
    files: Vec<PathBuf>,
    /// What the rules this walk used hash to, for the index to record.
    exclude: u64,
}

fn walk_notes(vault: &Path, target: Target) -> Result<Walk> {
    let notes = notes_root(vault)?;
    let excludes = Excludes::read(vault, &notes)?;
    let rules: Vec<&Rule> = excludes.rules(target).collect();
    let mut files = Vec::new();
    org_files(&notes, &notes, &rules, &mut files)?;
    files.sort();
    Ok(Walk { notes, files, exclude: excludes.hash(target) })
}

/// fastText's `lid.176`, product-quantized to 917 kB.  Fetched on first use
/// rather than vendored: it is CC BY-SA 3.0 while this is MIT, and downloading
/// keeps it out of the distribution so ShareAlike never engages.
const LID_URL: &str = "https://dl.fbaipublicfiles.com/fasttext/supervised-models/lid.176.ftz";

/// The classifier and the set of languages it knows.
///
/// The languages are read from the model rather than listed here, so the two can
/// never drift.
struct Lid {
    model: FastText,
    langs: std::collections::HashSet<String>,
}

impl Lid {
    /// Is CODE a language the classifier knows?  Compared on the primary subtag,
    /// since the model speaks `de` where a vault speaks `de-DE`.
    fn knows(&self, code: &str) -> bool {
        self.langs.contains(&lexical::primary_subtag(code))
    }
}

/// The loaded classifier, shared for the run.  `FastText` is `Sync`, and loading
/// costs ~20 ms, which is not worth paying per note.
fn lid_path() -> PathBuf {
    xdg_cache().join("org-semantic").join("lid.176.ftz")
}

fn classifier() -> Result<&'static Lid> {
    static LID: OnceLock<Lid> = OnceLock::new();
    if let Some(l) = LID.get() {
        return Ok(l);
    }
    // **One loader at a time, and the `get` repeated inside it.** Every thread
    // that missed above would otherwise fetch and load its own copy, and the
    // losers' work is thrown away by `LID.set` — so the cost is pure, and it
    // was not only cost. Measured with the classifier deleted first: **nine of
    // ten runs of the unit suite failed**, a declared `it-IT` coming back as the
    // vault's default, because the download's staging file was shared (see
    // below) and a thread could load one mid-write. `accept_declared` reports
    // that as "no such language" — `is_ok_and` keeps no error — so a cold first
    // run silently ignored some notes' `# ltex:` declarations.
    //
    // Not `get_or_init`: its closure cannot fail, and the alternative —
    // `OnceLock<Result<..>>` — would cache a transient network error for the
    // life of the process, which under `serve` means until the editor exits.
    // The double check is the same shape `Server::semantic` uses, and `lock`
    // recovers from poisoning rather than making one failed load permanent.
    static LOADING: Mutex<()> = Mutex::new(());
    let _one_at_a_time = lock(&LOADING);
    if let Some(l) = LID.get() {
        return Ok(l);
    }
    let path = lid_path();
    if !path.exists() {
        let dir = path.parent().expect("joined path has a parent");
        fs::create_dir_all(dir)?;
        // Silent on purpose.  This has no journal to go through — `classifier`
        // is a `OnceLock` accessor reached from everywhere — and `prepare_lang`,
        // which does, announces the fetch with its size before calling here.
        let bytes = ureq::get(LID_URL).call()?.body_mut().read_to_vec()?;
        // Write beside the target and rename, so an interrupted download does
        // not leave a truncated file that later runs would happily load.
        //
        // **The staging name carries the pid, and that is load-bearing across
        // processes** — the lock above only orders threads within one. Two
        // vaults indexing at once is deliberately uncapped, and on a cold cache
        // that is two writers: `fs::write` truncates, so a shared name lets one
        // rename the other's half-written file into place, and the loser's
        // `rename` then fails for a file that is no longer there.
        let tmp = path.with_extension(format!("part.{}", std::process::id()));
        fs::write(&tmp, &bytes)?;
        fs::rename(&tmp, &path)?;
    }
    let mut model = FastText::new();
    model
        .load_model(path.to_str().ok_or_else(|| anyhow!("model path is not UTF-8"))?)
        .map_err(|e| anyhow!("loading {}: {e}", path.display()))?;
    let langs = model
        .get_labels()
        .map_err(|e| anyhow!("reading the model's languages: {e}"))?
        .0
        .iter()
        .map(|l| l.trim_start_matches("__label__").to_ascii_lowercase())
        .collect();
    let _ = LID.set(Lid { model, langs });
    Ok(LID.get().expect("just set"))
}

/// Fetch and load the classifier before any work starts, so a failed download is
/// an error on the way in rather than a panic part-way through a long run.
///
/// Unconditional even when a single configured language means nothing will be
/// classified: the model is still what says whether a language exists, and
/// `index` is already downloading an embedding model two orders of magnitude
/// larger.
///
/// Called once per `index`, ahead of both indexes rather than inside either,
/// since both record a language now.  A `--both` run that prepared per index
/// would warn about an unknown language code twice.
///
/// It is **not** gated on anything having changed, and that costs a measurable
/// amount: a semantic run with nothing stale went from 7.7 ms to 17.4 ms on a
/// 300-note vault (medians of 40, and the whole difference is this call).  Paid
/// anyway, for the reason above — the load is also what says whether a configured
/// language exists, and a run that skipped it would not check.  Under `serve` it
/// is charged once per process, since `classifier` caches in a `OnceLock`.
fn prepare_lang(lang: &LangConfig, j: &mut Journal) -> Result<()> {
    // Noted rather than merely printed: over `serve` this is minutes of network
    // with no reply yet, and afterwards it is the only explanation for why a
    // five-second index took ninety.  Recorded, not remarked — `classifier`
    // announces it live on the terminal as it happens.
    let fetching = !lid_path().exists();
    if fetching {
        // Said *before* the wait, which is the whole point of saying it, and
        // said as a plain line rather than drawn: the `tty` guard exists for
        // things redrawn in place, and a run with its output in a log file
        // still deserves to know why it is about to sit there.
        let size = head_size(LID_URL);
        j.remark(Remark::new(
            "model-downloaded",
            fetching_now("the language classifier", size, ""),
        ));
        j.progress(&Progress::new("lexical", "download", "bytes", 0, 0.0).maybe_sized(size));
    }
    let lid = classifier()?;
    if fetching {
        j.progress_done();
    }
    for l in lang.languages.iter().filter(|l| !lid.knows(l)) {
        j.remark(Remark::new(
            "unknown-configured-language",
            format!("`{l}` is not a language the classifier knows"),
        ));
    }
    Ok(())
}

/// How many labels to ask for when the answer is restricted: all of them, so
/// the best *allowed* language is found even when it ranks last.
const LID_LABELS: i32 = 176;

/// Classify prose, returning the code fastText emits — two letters for most of
/// its 176 languages, which is what ltex and the rest of this speak.
///
/// Applied per note rather than per chunk: a chunk can be a two-line heading,
/// and a classifier given two lines guesses.  A whole note is usually enough.
///
/// With a non-empty CANDIDATES the answer is the highest-ranked language in that
/// set, which is the cure for confident nonsense on notes that are mostly
/// attachment links or shell snippets: a vault written in English and German
/// cannot be told one of its notes is Portuguese.  The winning candidate is
/// returned as the caller spelled it, so a regional variant survives.
fn detect_lang(prose: &str, candidates: &[&str]) -> String {
    // Newlines separate documents for fastText, so a multi-line note would be
    // classified by its first line alone.
    let text = prose.replace('\n', " ");
    let k = if candidates.is_empty() { 1 } else { LID_LABELS };
    let preds = classifier()
        .expect("classifier loaded by prepare_lang")
        .model
        .predict(&text, k, 0.0)
        .unwrap_or_default();
    let mut ranked = preds.iter().map(|p| p.label.trim_start_matches("__label__"));
    if candidates.is_empty() {
        return ranked.next().unwrap_or("en").to_string();
    }
    ranked
        .find_map(|code| candidates.iter().find(|c| lang_matches(c, code)))
        // Only reachable if a candidate is not one of the 176, e.g. a typo.
        .unwrap_or(&candidates[0])
        .to_string()
}

/// The value that stands for "classify this note", accepted by `--lang` and
/// spelled as ltex-ls-plus spells it.
const LANG_AUTO: &str = "auto";

/// The magic-comment keyword, spelled as ltex-ls-plus spells it.
const LTEX_KEYWORD: &str = "ltex";

/// Read a language from an ltex magic comment, e.g. `# ltex: language=de-DE`.
///
/// Deliberately ltex-ls-plus' syntax rather than something new: a note that
/// declares its language for grammar checking has already said what this needs
/// to know, and one annotation serving both is better than two that can drift.
/// Fixed at `ltex` rather than configurable.  A custom keyword would defeat the
/// reason for reusing ltex's syntax — that one annotation serves both the
/// grammar checker and this — and, unlike `--lang` and `--fold`, it is recorded
/// nowhere, so forgetting it on a later incremental run would parse the notes it
/// touches differently from the ones it does not.  `# ltex: language=de-DE` is an
/// org comment; writing one costs nothing and requires no ltex.
///
/// Applies from its own line onward, as ltex does, so a note may switch
/// part-way.
fn ltex_language(line: &str) -> Option<String> {
    let t = line.trim().trim_start_matches('#').trim();
    let rest = strip_prefix_ci(t, &format!("{LTEX_KEYWORD}:"))?;
    for part in rest.split_whitespace() {
        if let Some(v) = strip_prefix_ci(part, "language=") {
            let v = v.trim().trim_matches('"');
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

/// A note's path relative to the vault root — what chunks and the manifest
/// store, so the index survives the vault being moved.
fn rel_path(vault: &Path, f: &Path) -> String {
    f.strip_prefix(vault).unwrap_or(f).to_string_lossy().into_owned()
}

/// Which index is being built.  The two apply different block policies on
/// purpose, so chunking has to know which one it is feeding.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Target {
    Semantic,
    Lexical,
}

/// What becomes of a block's body in the semantic index.
///
/// `"placeholder"` is the one worth having: dropping a block outright glues the
/// paragraph before it to the one after, which reads as an adjacency the note
/// never had, and loses the fact that there *was* a snippet — which is part of
/// what the section is about. Leaving `[src bash]` keeps the seam and the fact,
/// without forty lines of shell drowning the prose around it.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(untagged)]
enum InSemantic {
    /// `true` embeds the body, `false` drops it.
    Body(bool),
    Marker(Marker),
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
enum Marker {
    Placeholder,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Debug)]
#[serde(deny_unknown_fields)]
struct BlockPolicy {
    semantic: InSemantic,
    /// No placeholder here: labelling something in an exact-match index would
    /// only make `[src]` a searchable term.
    lexical: bool,
}

impl BlockPolicy {
    const fn new(semantic: InSemantic, lexical: bool) -> Self {
        BlockPolicy { semantic, lexical }
    }
}

/// Per block kind.  A struct rather than a map so an unknown kind is a typo
/// caught at parse time, not a rule that silently governs nothing.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(deny_unknown_fields, default)]
struct Blocks {
    src: BlockPolicy,
    example: BlockPolicy,
    /// Babel output: generated, often long, and nobody looks for it by meaning.
    results: BlockPolicy,
    /// Quote and verse are prose someone chose to set off, not machine output,
    /// so they stay in both.
    quote: BlockPolicy,
    verse: BlockPolicy,
}

impl Default for Blocks {
    fn default() -> Self {
        use InSemantic::{Body, Marker as M};
        Blocks {
            src: BlockPolicy::new(M(Marker::Placeholder), true),
            example: BlockPolicy::new(M(Marker::Placeholder), true),
            results: BlockPolicy::new(Body(false), true),
            quote: BlockPolicy::new(Body(true), true),
            verse: BlockPolicy::new(Body(true), true),
        }
    }
}

impl Blocks {
    fn of(&self, kind: &str) -> BlockPolicy {
        match kind {
            "src" => self.src,
            "example" => self.example,
            "results" => self.results,
            "quote" => self.quote,
            "verse" => self.verse,
            // An unrecognised block is prose until proven otherwise: better to
            // index something unwanted than to drop a kind we never considered.
            _ => BlockPolicy::new(InSemantic::Body(true), true),
        }
    }
}

/// What to do with a heading's planning line — `DEADLINE:`, `SCHEDULED:`,
/// `CLOSED:`.
///
/// Split by index because the two want opposite things, the same way Babel
/// `#+RESULTS:` does. A date carries almost nothing an embedding can use, and in
/// a project file where nearly every heading has one it would open most chunks
/// with the same shape of noise. Looking one up by word is an ordinary thing to
/// want, though — "what was due on the first of September" is a lexical
/// question — so it stays there.
///
/// No placeholder: unlike a src block there is nothing to say a line was here
/// that the heading does not already say.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Debug)]
#[serde(deny_unknown_fields)]
struct PlanningLinePolicy {
    semantic: bool,
    lexical: bool,
}

impl Default for PlanningLinePolicy {
    fn default() -> Self {
        PlanningLinePolicy { semantic: false, lexical: true }
    }
}

impl PlanningLinePolicy {
    fn keeps(&self, target: Target) -> bool {
        match target {
            Target::Semantic => self.semantic,
            Target::Lexical => self.lexical,
        }
    }
}

/// How large a passage may get, in the unit each index actually cares about.
///
/// Two numbers rather than one because the two indexes are bounded by different
/// things. An embedding has a hard context limit, so the semantic budget is in
/// the model's own tokens — a character count is a proxy that drifts with the
/// content: chars-per-token runs about 2 in LaTeX-heavy notes to 4 in prose, and
/// German compounds tokenize worse than English, so one figure in characters
/// means different amounts of context in different notes of the same vault.
///
/// BM25 has no such limit, and the lexical index deliberately loads no
/// tokenizer — that is what makes `index --lexical` a second's work rather than
/// a model download. Its budget is therefore in characters, which it can measure
/// exactly, rather than an approximation of tokens it has no way to count.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Debug)]
#[serde(deny_unknown_fields)]
struct Chunking {
    /// Tokens per passage, heading included, as the embedding model counts them.
    semantic_tokens: usize,
    /// Characters per passage for the word index.
    lexical_chars: usize,
}

impl Default for Chunking {
    fn default() -> Self {
        // 350 keeps roughly the granularity the old 1500-character budget
        // produced — a median of 177 tokens and a p90 of 399 on a 951-note
        // vault — so moving to the right unit is not also a change in how
        // coarse a hit is.  Small enough that a hit points at a passage rather
        // than a whole note, large enough to carry its own context.
        Chunking { semantic_tokens: 350, lexical_chars: 1500 }
    }
}

impl Chunking {
    fn of(&self, target: Target) -> usize {
        match target {
            Target::Semantic => self.semantic_tokens,
            Target::Lexical => self.lexical_chars,
        }
    }
}

/// Indexing policy: what in a vault is worth indexing at all.
///
/// Kept in a file the user owns, wherever they like, and named with `--config`.
/// Once given it is cached in the state directory, so later runs need not
/// restate it — forgetting the flag must be safe, or a sticky setting is a trap.
///
/// Compared by **normalized content**, never by the file: reformatting, key
/// order, or writing it as `.eld` in Emacs and passing it over JSON-RPC must all
/// hash the same, or a cosmetic edit would cost a full re-embed.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(deny_unknown_fields, default)]
struct Config {
    /// The languages the vault is written in, as `--lang` spells them: one means
    /// no classification, several restrict the classifier, empty means `auto`.
    ///
    /// Here rather than a flag because it is index-defining and must be the same
    /// on every run: as a flag, forgetting it silently rebuilt the lexical index
    /// with English alone, losing German and Italian stemming without a word.
    languages: Vec<String>,
    /// Fold non-ASCII to ASCII before indexing, so `eleves` matches `élèves`.
    ///
    /// Named for diacritics because that is the case worth having; the filter is
    /// broader (`æ` becomes `ae`).  It does nothing for German, whose stemmer
    /// already strips umlauts.
    fold_diacritics: bool,
    /// What to do with each kind of block.
    blocks: Blocks,
    /// What to do with a heading's `DEADLINE:` / `SCHEDULED:` / `CLOSED:` line.
    planning_line: PlanningLinePolicy,
    /// How large a passage may get, per index.
    chunk: Chunking,
    /// Anything tagged with one of these is not indexed — the tag names what to
    /// leave out, not what to strip from the index.  `noexport` is org's own
    /// "not for consumption" marker and `ARCHIVE` its "put this away"; both
    /// inherit down the outline, which is what makes this a subtree rule rather
    /// than a per-heading one.
    ///
    /// Unknown keys are rejected rather than ignored, for the same reason
    /// unknown flags are: a typo that does nothing looks exactly like a setting
    /// that does nothing.
    exclude_tagged: Vec<String>,
    /// The vault's TODO keywords — this file's `org-todo-keywords`.
    ///
    /// Defaults to org's own default and nothing more. Here rather than
    /// compiled in because it decides what a heading *says*: a keyword we do
    /// not know stays in the title and is embedded with it, and one we invent
    /// is cut out of a title that never had it.
    ///
    /// A file's own `#+TODO:` / `#+SEQ_TODO:` / `#+TYP_TODO:` adds to this for
    /// that file, exactly as it adds to `org-todo-keywords` in Emacs.
    ///
    /// Order is not kept: org's sequence order drives cycling, which nothing
    /// here does. It is a set.
    todo_keywords: Vec<String>,
}

/// A list read as the set it means: sorted and deduplicated, so that reordering
/// it or repeating an entry is not a change worth a re-embed.
fn as_set(items: &[String]) -> Vec<String> {
    let mut v = items.to_vec();
    v.sort();
    v.dedup();
    v
}

impl Default for Config {
    fn default() -> Self {
        Config {
            languages: Vec::new(),
            fold_diacritics: false,
            blocks: Blocks::default(),
            planning_line: PlanningLinePolicy::default(),
            chunk: Chunking::default(),
            exclude_tagged: vec!["noexport".into(), "ARCHIVE".into()],
            todo_keywords: DEFAULT_TODO_KEYWORDS.iter().map(|s| (*s).into()).collect(),
        }
    }
}

impl Config {
    const KINDS: [&'static str; 5] = ["src", "example", "results", "quote", "verse"];

    /// The policy **as one index sees it**, hashed.
    ///
    /// Per index, not global: `blocks.src.lexical` cannot affect an embedding,
    /// so changing it must not force a re-embed.  A single hash over the whole
    /// config made every lexical-only edit cost minutes on the semantic side.
    fn hash_for(&self, target: Target) -> u64 {
        // Both indexes share what is excluded, what counts as a keyword — a
        // keyword is cut out of the heading before either one sees it — and the
        // languages.  `languages` was lexical-only for as long as only the
        // lexical index recorded a language; now that both do, both are wrong
        // about a chunk's label when the list moves, and the semantic side is
        // wrong *silently*: it parses, and answers `lang:it-IT` with nothing.
        // The price is real and accepted — the remedy is `--full`, which
        // discards the previous index and re-embeds the corpus, minutes where
        // the lexical rebuild is seconds.  A cheaper relabel is available in
        // principle, since `chunk_key` excludes the language and so every vector
        // could be carried; it is not built, because this failure is loud and
        // the list is a once-in-a-vault's-life setting.
        let mut key = format!(
            "tags={};todo={};langs={}",
            as_set(&self.exclude_tagged).join(","),
            as_set(&self.todo_keywords).join(","),
            self.languages.join(",")
        );
        if target == Target::Lexical {
            // Folding picks a filter for the analyzer, which only this index has.
            key.push_str(&format!(";fold={}", self.fold_diacritics));
        }
        for kind in Self::KINDS {
            let p = self.blocks.of(kind);
            let v = match target {
                Target::Semantic => describe_semantic(p.semantic).to_string(),
                Target::Lexical => p.lexical.to_string(),
            };
            key.push_str(&format!(";{kind}={v}"));
        }
        key.push_str(&format!(";planning_line={}", self.planning_line.keeps(target)));
        // Only this index's own budget: the other one cannot move a boundary here.
        key.push_str(&format!(";chunk={}", self.chunk.of(target)));
        content_hash(key.as_bytes())
    }

    /// Does a chunk carrying TAGS fall outside what should be indexed?
    fn excluded(&self, tags: &[String]) -> bool {
        tags.iter().any(|t| self.exclude_tagged.iter().any(|x| x.eq_ignore_ascii_case(t)))
    }

    fn read(path: &Path) -> Result<Config> {
        let bytes = fs::read(path).with_context(|| format!("reading config {}", path.display()))?;
        let cfg: Config = serde_json::from_slice(&bytes)
            .with_context(|| format!("parsing config {}", path.display()))?;
        cfg.check().with_context(|| format!("in config {}", path.display()))?;
        Ok(cfg)
    }

    /// Settings that parse but cannot be honoured.
    ///
    /// Both bounds below would otherwise pass silently and do nothing — the
    /// same reason an unknown key is an error rather than ignored.
    fn check(&self) -> Result<()> {
        let t = self.chunk.semantic_tokens;
        if t > TOKEN_LIMIT {
            return Err(anyhow!(
                "chunk.semantic_tokens is {t}, more than the {TOKEN_LIMIT} tokens the \
                 embedding model reads in one pass; the rest would be truncated in silence"
            ));
        }
        // Small budgets are workable — the body's share adapts to them — but
        // below this a passage is too short to be worth embedding on its own.
        if t < MIN_BODY / 2 {
            return Err(anyhow!(
                "chunk.semantic_tokens is {t}; a passage that short carries too little to \
                 embed on its own.  Use at least {}",
                MIN_BODY / 2
            ));
        }
        if self.chunk.lexical_chars == 0 {
            return Err(anyhow!("chunk.lexical_chars is 0, which would index nothing"));
        }
        Ok(())
    }
}

fn describe_semantic(v: InSemantic) -> &'static str {
    match v {
        InSemantic::Body(true) => "true",
        InSemantic::Body(false) => "false",
        InSemantic::Marker(_) => "\"placeholder\"",
    }
}

const CONFIG_FILE: &str = ".org-semantic-config.json";

/// The policy to index with: the vault's own file, else the defaults.
///
/// It was a flag whose value was copied into the state directory, so that
/// later runs need not repeat it.  That put a file nothing can rebuild inside a
/// cache, and it needed a rule for a copy that would not parse, a rule for a
/// copy that had gone, and a comparison against the copy to say what had moved.
/// A file that is simply there needs none of them.
///
/// A file that is present and will not read is an error.  It is the user's, like
/// the exclusion list beside it, so a mistake in it must stop the command rather
/// than quietly index under something else.
fn resolve_config(vault: &Path, notes: &Path, given: Option<&Path>) -> Result<Config> {
    refuse_old_place(vault, "config.json", CONFIG_FILE)?;
    if let Some(p) = given {
        return Config::read(p);
    }
    match user_file(vault, notes, CONFIG_FILE) {
        Some(p) => Config::read(&p),
        None => Ok(Config::default()),
    }
}

/// Refuse to act on an index built under a different policy.
///
/// Not a silent rebuild: a config file can change without the user acting — a
/// `git pull` brings a colleague's edit — and spending minutes re-embedding on
/// something they did not do is exactly the surprise to avoid.
///
/// REMEDY is how the caller can say yes, which differs by caller: `--full` for
/// the CLI, a reindex request for an editor that has just been told its own
/// settings no longer match the index it is searching.
/// How the CLI says yes.  `serve` names its own, since an editor has no flags.
const CLI_REMEDY: &str = "pass --full to rebuild under the new one";

/// The policy an index records, or `None` when this binary cannot read that
/// index at all.
///
/// A record from an older layout is ignored rather than compared.  Such an
/// index is refused for its version anyway, by the reader that then rebuilds it
/// and says so, and comparing its policy first would blame a change the user
/// never made.  That ordering is what lets a future version key on a new
/// setting: raise the layout number with it, and the run reports an index older
/// than this tool instead of a policy that moved.
fn recorded_policy(dir: &Path) -> Option<u64> {
    let m: Manifest = stored_hash(&dir.join("manifest.json"))?;
    (m.version == INDEX_VERSION).then_some(m.config)
}

/// The same, for the word index, whose version lives in its analyzer key.
fn recorded_lex_policy(dir: &Path) -> Option<u64> {
    let m: LexManifest = stored_hash(&lex_manifest_path(dir))?;
    lexical::Analyzer::from_key(&m.key).map(|_| m.config)
}

fn check_config(previous: Option<u64>, cfg: &Config, target: Target, remedy: &str) -> Result<()> {
    let what = match target {
        Target::Semantic => "semantic",
        Target::Lexical => "lexical",
    };
    let Some(prev) = previous else { return Ok(()) };
    if prev == cfg.hash_for(target) {
        return Ok(());
    }
    // It does not say which setting moved, and there is nothing to say it with:
    // the index records a hash and not a copy of the policy.  That is enough,
    // because the person who edited the file is the person reading this.
    //
    // Three cases used to be answered here, and two of them existed only
    // because the policy was cached: a copy that had gone, and a copy that
    // read the same while the hash did not.  The file is simply there now.
    Err(fault(
        "config-drift",
        serde_json::json!({ "target": what, "remedy": "reindex-full" }),
        format!(
            "the {what} index was built under a different policy than {CONFIG_FILE} now \
             holds\n\
             {remedy}"
        ),
    ))
}

/// Where a note's language comes from: the languages the vault is written in,
/// as `--lang` spelled them.
///
/// The length of the list decides the whole policy:
///
/// - **one** — every note that does not declare its own is that language, and
///   no prediction is made.  The classifier is still loaded, and fetched if it
///   is absent: `prepare_lang` does that unconditionally, because the model is
///   also what says whether a language code exists.
/// - **several** — the classifier runs, restricted to answering with one of them
/// - **none** — `--lang auto`: the classifier runs unrestricted, all 176
#[derive(Clone, Debug, Default)]
struct LangConfig {
    /// Empty by default, which means every note is classified.
    ///
    /// It was `["en-US"]`, mirroring `lsp-ltex-plus-language`.  A list of one
    /// does not mean "probably this language" — it means *never classify* — so
    /// that default was the one value that could not correct itself: wrong on
    /// every note of a vault written in something else, for ever, with nothing
    /// to see.  Told nothing, detect.  See CLAUDE.md for what was weighed,
    /// including why the system locale is not the answer either.
    languages: Vec<String>,
}

impl LangConfig {
    /// From a comma-separated spelling, as the tests write it.  The policy file
    /// gives an array, so nothing in production parses this.
    #[cfg(test)]
    fn parse(spec: &str) -> Self {
        let languages = if spec.trim().eq_ignore_ascii_case(LANG_AUTO) {
            Vec::new()
        } else {
            spec.split(',').map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect()
        };
        LangConfig { languages }
    }

    /// Does a note without its own declaration need classifying?
    fn detects(&self) -> bool {
        self.languages.len() != 1
    }

    /// What the classifier may answer with; empty means anything.
    fn candidates(&self) -> Vec<&str> {
        if self.detects() {
            self.languages.iter().map(String::as_str).collect()
        } else {
            Vec::new()
        }
    }

    /// The language written on a chunk that declares nothing.  With one
    /// language that is the answer; otherwise it is a placeholder the
    /// classifier replaces once it has seen the whole note.
    fn undeclared(&self) -> &str {
        match self.languages.as_slice() {
            [only] => only,
            _ => LANG_AUTO,
        }
    }

    /// What a note's own `# ltex: language=…` is worth.
    ///
    /// A declaration wins over everything, including a `--lang` list that does
    /// not mention it — the list says what the classifier may *guess*, never
    /// what a note may *state*.  The one exception is a language the classifier
    /// has never heard of, which is a typo far more often than a real language;
    /// that falls back to the first configured language, the vault's default.
    /// Under `auto` there is no such default, so the note is classified instead.
    fn accept_declared(&self, declared: &str) -> Option<String> {
        classifier().is_ok_and(|lid| lid.knows(declared)).then(|| declared.to_string())
    }
}

/// The language policy in force while chunking, and where a note's bad
/// declaration is reported.
///
/// One parameter rather than two because the journal is only ever wanted where
/// the policy is: a caller with no language has nowhere to report a bad `# ltex:`
/// declaration either.
struct Lang<'a> {
    cfg: &'a LangConfig,
    journal: &'a mut Journal,
}

impl Lang<'_> {
    /// What a note's own `# ltex: language=…` is worth, and what to say when it
    /// is worth nothing.  See [`LangConfig::accept_declared`] for the rule.
    fn declared(&mut self, declared: &str, note: &str, line: usize) -> String {
        if let Some(known) = self.cfg.accept_declared(declared) {
            return known;
        }
        let (chosen, how) = match self.cfg.languages.first() {
            Some(default) => (default.clone(), format!("using `{default}` instead")),
            None => (self.cfg.undeclared().to_string(), "classifying it instead".into()),
        };
        self.journal.remark(
            Remark::new(
                "unknown-declared-language",
                format!("unknown language `{declared}`, {how}"),
            )
            .at(note)
            .on_line(line),
        );
        chosen
    }
}

// ----------------------------------------------------------------- chunking

/// TODO keywords recognised when a file declares none of its own.
///
/// Exactly org's default — `org-todo-keywords` is `((sequence "TODO" "DONE"))`
/// and nothing more. This list used to carry the familiar NEXT / WAITING /
/// SOMEDAY / CANCELLED set as well, which is Bernt Hansen's org guide and Doom
/// rather than org, and guessing at it was wrong in the direction that hides
/// the mistake: under stock settings `* NEXT Rewire the trap` really does have
/// no keyword and really is titled "NEXT Rewire the trap", so stripping NEXT
/// meant disagreeing with the user's own Emacs and then embedding our version.
///
/// A vault whose owner configured more says so in `todo_keywords`, or per file
/// with `#+TODO:`. An editor that can read `org-todo-keywords` should pass it
/// through rather than making anyone restate it.
const DEFAULT_TODO_KEYWORDS: &[&str] = &["TODO", "DONE"];

/// Org's planning keywords, from `org-planning-line-re`.
///
/// Matched case-sensitively, as org matches them: `org-element-planning-parser`
/// binds `case-fold-search` to nil, so a sentence opening "Deadline: …" is
/// prose and stays.
const PLANNING_KEYWORDS: [&str; 3] = ["DEADLINE:", "SCHEDULED:", "CLOSED:"];

/// Is this the planning line belonging to the heading just above it?
///
/// Org is strict about where one may sit — `org-at-planning-p` requires the line
/// immediately after the headline — and so is this, because the position is the
/// only thing separating a deadline from a paragraph that begins by quoting one.
/// A single line may carry more than one keyword, which is why this asks whether
/// the line *starts* with any of them rather than trying to parse the timestamps
/// after it: they are metadata either way, and org's own timestamp grammar is
/// more than is needed to decide that.
fn is_planning_line(line: &str) -> bool {
    let t = line.trim_start_matches([' ', '\t']);
    PLANNING_KEYWORDS.iter().any(|k| t.starts_with(k))
}

/// A keyword as written in `#+TODO:`, reduced to the keyword itself.
///
/// Org lets each one carry a fast-selection key and state-change logging in
/// parentheses — `WAIT(w)`, `WAIT(w!)`, `WAIT(w@/!)`, `WAIT(@/@)` — and matches
/// headings against the bare name. Keeping the suffix meant registering a token
/// no heading could ever equal, so a file declaring `WAIT(w@/!)` had its WAIT
/// headings left with the keyword sitting in their title, and in the text that
/// was then embedded.
fn todo_keyword_name(spec: &str) -> &str {
    match spec.find('(') {
        Some(i) => &spec[..i],
        None => spec,
    }
}

/// What a heading line says, once its markup is taken off.
struct Headline {
    level: usize,
    todo: Option<String>,
    priority: Option<char>,
    text: String,
    tags: Vec<String>,
}

/// Parse `** TODO [#A] Fix the laser :hardware:urgent:`.
///
/// Each part is optional and order is fixed by org: stars, keyword, priority,
/// title, tags.  Anything unrecognised stays in the title rather than being
/// dropped, so a heading is never silently truncated.
fn parse_headline(line: &str, todo_keywords: &[String]) -> Option<Headline> {
    let level = heading_level(line)?;
    let mut rest = line[level..].trim();

    let todo = rest
        .split_whitespace()
        .next()
        .filter(|w| todo_keywords.iter().any(|k| k == w))
        .map(str::to_string);
    if let Some(k) = &todo {
        rest = rest[k.len()..].trim_start();
    }

    let mut priority = None;
    if let Some(after) = rest.strip_prefix("[#") {
        let mut cs = after.chars();
        if let (Some(c), Some(']')) = (cs.next(), cs.next()) {
            priority = Some(c);
            rest = after[c.len_utf8() + 1..].trim_start();
        }
    }

    // Tags are a trailing `:a:b:` run, and org allows word characters plus
    // @#%_ inside them.  Checked rather than assumed: a heading ending in a
    // bare ratio like "2:1" must not be read as a tag block.
    let mut tags = Vec::new();
    if let Some((head, last)) = rest.rsplit_once(char::is_whitespace) {
        if last.len() > 2 && last.starts_with(':') && last.ends_with(':') {
            let parts: Vec<&str> = last.trim_matches(':').split(':').collect();
            let ok = !parts.is_empty()
                && parts.iter().all(|t| {
                    !t.is_empty() && t.chars().all(|c| c.is_alphanumeric() || "_@#%-".contains(c))
                });
            if ok {
                tags = parts.iter().map(|t| t.to_string()).collect();
                rest = head.trim_end();
            }
        }
    }

    Some(Headline { level, todo, priority, text: rest.to_string(), tags })
}

/// Split `:a:b:` as written by `#+filetags:`, tolerating a bare space-separated
/// list, which org also accepts.
fn parse_tag_list(s: &str) -> Vec<String> {
    s.split(|c: char| c == ':' || c.is_whitespace())
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect()
}

/// Split TEXT into chunks, one per heading, further split when a section runs
/// past the budget this index is packed to.
///
/// REL is the note's path relative to the vault root, and is what the chunk
/// stores.  PATH is only used to fall back to the filename when a note has no
/// `#+title:`.
///
/// Deliberately not a full org parser: for deciding where one passage ends and
/// the next begins, headings, property drawers and tags are the whole of what
/// matters, and the available Rust org parsers are alpha-stage.
/// Chunk one note.
///
/// LANG is given for both indexes, and `None` only where there is nothing to
/// report a bad declaration to.  It was `None` for the whole semantic side, on
/// the grounds that an embedding is not stemmed and a label there would be for
/// its own sake — which was true of *retrieval* and false of the question a
/// reader actually asks, "show me only the German notes".  The lexical index
/// needs a language to pick a stemmer; the semantic index needs one to answer
/// `lang:`, and nothing else about it changes.
/// The line left where a block's body was: enough to say what stood here.
fn placeholder(kind: &str, arg: &str) -> String {
    if arg.is_empty() || arg.starts_with(':') {
        format!("[{kind}]")
    } else {
        format!("[{kind} {arg}]")
    }
}

fn chunk_file(
    path: &Path,
    rel: &str,
    text: &str,
    lang: Option<&mut Lang<'_>>,
    cfg: &Config,
    target: Target,
    budget: &Budget,
) -> Vec<Chunk> {
    #[cfg(test)]
    if PLANTED_PANIC.with(|p| p.borrow().as_deref() == Some(rel)) {
        panic!("planted in {rel}");
    }
    let measure = budget.measure;
    // The unit the caller measures in decides which budget applies: the
    // semantic index counts the model's tokens, the lexical one characters.
    let limit = cfg.chunk.of(target);
    let mut chunks = Vec::new();
    let mut stack: Vec<String> = Vec::new();
    // Tags of each open heading, so a chunk can inherit from every ancestor.
    let mut tag_stack: Vec<Vec<String>> = Vec::new();
    let mut todo_stack: Vec<Option<String>> = Vec::new();
    let mut prio_stack: Vec<Option<char>> = Vec::new();
    let mut title = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let mut file_tags: Vec<String> = Vec::new();
    // The vault's own, which a file may add to below.
    let mut todo_keywords: Vec<String> = cfg.todo_keywords.clone();
    let mut file_id: Option<String> = None;
    let mut cur_id: Option<String> = None;
    let mut cur_line = 1usize;
    // Kept lines, grouped into paragraphs as they arrive, each remembering the
    // raw-file lines it came from.
    let mut paras: Vec<Para> = Vec::new();
    // Whether the last paragraph is still taking lines; a blank line closes it.
    let mut open = false;
    // The paragraph a collapsed block or literal run stands in for, so its span
    // can be widened over the lines it replaced.
    let mut stands_for: Option<usize> = None;
    let mut in_drawer = false;
    // The block whose body we are inside, and whether to keep it.
    let mut in_block: Option<bool> = None;
    // Where a kept block's `#+begin_` line is, until its body has claimed it.
    //
    // The marker itself is never part of a chunk's *text* — nothing is gained by
    // embedding or indexing `#+begin_src sh` — but it has to be inside the
    // **span**, or a passage that begins inside a long block starts at the first
    // line of code and ends at an `#+end_` with no beginning.  Anything reading
    // the note back over that span then sees a block that never opened: org
    // fontifies the code as prose, and a human reads a stray end marker.
    // Measured before this existed, on a 90-line block whose marker was line 5:
    // the span came back 6..96.
    let mut block_opened_at: Option<usize> = None;
    // `#+RESULTS:` and bare `: ` fixed-width lines are literal too, but have no
    // `#+end_`; they run until something that is not one of them.
    let mut literal_run: Option<bool> = None;
    let mut seen_heading = false;
    // Set by a heading, cleared by whatever line follows: only the line directly
    // beneath a headline can be its planning line.
    let mut at_planning = false;
    let mut lang = lang;
    let mut cur_lang = lang.as_deref().map(|l| l.cfg.undeclared().to_string()).unwrap_or_default();

    // Collected first: `#+filetags:` and `#+TODO:` may appear after content, and
    // they apply to the whole file either way.  Not inside a block, where org
    // reads them as the block's text.  A headline ends a block, as below.
    let mut blocked = false;
    for line in text.lines() {
        let t = line.trim();
        if heading_level(line).is_some() {
            blocked = false;
            continue;
        }
        if blocked {
            blocked = strip_prefix_ci(t, "#+end_").is_none();
            continue;
        }
        if strip_prefix_ci(t, "#+begin_").is_some() {
            blocked = true;
        } else if let Some(rest) = strip_prefix_ci(t, "#+filetags:") {
            file_tags.extend(parse_tag_list(rest));
        } else {
            // All three are org's own in-buffer declarations and all three add
            // keywords: `#+TODO:` and `#+SEQ_TODO:` are stages, `#+TYP_TODO:`
            // is types (who or what rather than how far along).  The
            // distinction decides how `org-todo` cycles, which is not our
            // business — for reading a heading, a keyword is a keyword.
            let declared = ["#+todo:", "#+seq_todo:", "#+typ_todo:"]
                .iter()
                .find_map(|k| strip_prefix_ci(t, k));
            if let Some(rest) = declared {
                todo_keywords.extend(
                    parse_tag_list(rest)
                        .iter()
                        // `|` separates not-done from done.  Both are keywords
                        // and neither belongs in a heading's title, so the
                        // split itself carries nothing we need.
                        .filter(|w| *w != "|")
                        .map(|w| todo_keyword_name(w).to_string())
                        .filter(|w| !w.is_empty()),
                );
            }
        }
    }

    let flush = |chunks: &mut Vec<Chunk>,
                 paras: &[Para],
                 stack: &[String],
                 tag_stack: &[Vec<String>],
                 todo_stack: &[Option<String>],
                 prio_stack: &[Option<char>],
                 title: &str,
                 file_tags: &[String],
                 id: &Option<String>,
                 heading_line: usize,
                 lang: &str,
                 leaf: bool| {
        // A heading with no text is a passage of its own only if no
        // subheading carries its words in the heading path.  A note with no
        // heading and no text is a passage of its title.  A `# ltex:` line
        // ends no section.
        if paras.is_empty() && !leaf {
            return;
        }
        let heading = if stack.is_empty() {
            title.to_string()
        } else {
            format!("{} > {}", title, stack.join(" > "))
        };
        // File tags, then every ancestor's, deduplicated but order-stable.
        let mut tags: Vec<String> = Vec::new();
        for t in file_tags.iter().chain(tag_stack.iter().flatten()) {
            if !tags.iter().any(|x| x == t) {
                tags.push(t.clone());
            }
        }
        // Excluded subtrees are dropped here, where inheritance has already been
        // resolved: `:noexport:` on an ancestor covers everything beneath it.
        if cfg.excluded(&tags) {
            return;
        }
        let todo = todo_stack.iter().rev().find_map(|t| t.clone());
        let priority = prio_stack.iter().rev().find_map(|p| *p);
        // Exactly what precedes the body in the stored string comes out of the
        // budget once, here, where the heading is known.  A path too long to
        // leave the body any room is cut down rather than left to overrun the
        // model, which would truncate the body instead.
        let embed_heading = fit_heading(&heading, budget, limit);
        let measured = embed_heading.as_deref().unwrap_or(&heading);
        let room = limit.saturating_sub(measure(&budget.prelude(measured))).max(body_share(limit));

        // The heading line is the whole passage.
        if paras.is_empty() {
            chunks.push(Chunk {
                path: rel.to_string(),
                id: id.clone(),
                heading: heading.clone(),
                heading_line,
                start_line: heading_line,
                end_line: heading_line,
                tags: tags.clone(),
                todo: todo.clone(),
                priority,
                lang: lang.to_string(),
                hash: chunk_key(measured, ""),
                text: String::new(),
                embed_heading: embed_heading.clone(),
            });
            return;
        }

        for piece in split_to_fit(paras, measure, room) {
            chunks.push(Chunk {
                path: rel.to_string(),
                id: id.clone(),
                heading: heading.clone(),
                heading_line,
                start_line: piece.start,
                end_line: piece.end,
                tags: tags.clone(),
                todo: todo.clone(),
                priority,
                lang: lang.to_string(),
                // Keyed on what was embedded, so shortening an over-long
                // heading invalidates the vectors built from the old one.
                hash: chunk_key(measured, &piece.text),
                text: piece.text,
                embed_heading: embed_heading.clone(),
            });
        }
    };

    for (i, line) in text.lines().enumerate() {
        let n = i + 1;
        let trimmed = line.trim();

        // Consumed here rather than wherever a `DEADLINE:` turns up, because
        // only this position makes it org's planning line — and cleared by
        // *any* line, so it cannot reach past a property drawer.  Org parses a
        // heading as planning-then-drawer, so a deadline below the drawer is a
        // paragraph that mentions one, and stays.
        let planning = at_planning && is_planning_line(line);
        at_planning = false;
        if planning && !cfg.planning_line.keeps(target) {
            continue;
        }

        if in_drawer {
            if trimmed.eq_ignore_ascii_case(":END:") {
                in_drawer = false;
            } else if let Some(rest) = strip_prefix_ci(trimmed, ":ID:") {
                let id = Some(rest.trim().to_string());
                if seen_heading {
                    cur_id = id;
                } else {
                    file_id = id.clone();
                    cur_id = id;
                }
            }
            continue;
        }
        // Inside a block a drawer is the block's text.  Org does not
        // comma-escape it, so an example of a drawer is common in notes.
        if in_block.is_none() && trimmed.eq_ignore_ascii_case(":PROPERTIES:") {
            in_drawer = true;
            continue;
        }

        if let Some(h) = parse_headline(line, &todo_keywords) {
            flush(
                &mut chunks,
                &paras,
                &stack,
                &tag_stack,
                &todo_stack,
                &prio_stack,
                &title,
                &file_tags,
                &cur_id,
                cur_line,
                &cur_lang,
                h.level <= stack.len(),
            );
            paras.clear();
            open = false;
            // Org reads a column-0 headline even inside a block, so it ends the
            // block.  `stands_for' indexed the paragraphs just cleared.
            in_block = None;
            stands_for = None;
            block_opened_at = None;
            // A run of `: ' lines ends here too, so the next section starts its own.
            literal_run = None;
            let depth = h.level.saturating_sub(1);
            stack.truncate(depth);
            tag_stack.truncate(depth);
            todo_stack.truncate(depth);
            prio_stack.truncate(depth);
            while stack.len() < depth {
                stack.push(String::new());
                tag_stack.push(Vec::new());
                todo_stack.push(None);
                prio_stack.push(None);
            }
            stack.push(h.text);
            tag_stack.push(h.tags);
            todo_stack.push(h.todo);
            prio_stack.push(h.priority);
            // Inherited until the node declares its own in the drawer below.
            cur_id = file_id.clone();
            cur_line = n;
            seen_heading = true;
            at_planning = true;
            continue;
        }

        // Not inside a block, where these lines are the block's text.
        if let Some(rest) = strip_prefix_ci(trimmed, "#+title:").filter(|_| in_block.is_none()) {
            title = rest.trim().to_string();
            continue;
        }
        // Takes effect from here on, so a note may switch language part-way.
        if let Some((policy, l)) =
            lang.as_deref_mut().filter(|_| in_block.is_none()).zip(ltex_language(line))
        {
            flush(
                &mut chunks,
                &paras,
                &stack,
                &tag_stack,
                &todo_stack,
                &prio_stack,
                &title,
                &file_tags,
                &cur_id,
                cur_line,
                &cur_lang,
                false,
            );
            paras.clear();
            open = false;
            stands_for = None;
            literal_run = None;
            cur_lang = policy.declared(&l, rel, n);
            continue;
        }
        // Blocks: what happens to the body is policy, not prose.
        if let Some(keep) = in_block {
            if strip_prefix_ci(trimmed, "#+end_").is_some() {
                if let Some(i) = stands_for {
                    paras[i].end = n;
                } else if keep {
                    if let Some(last) = paras.last_mut() {
                        last.end = n;
                    }
                }
                stands_for = None;
                in_block = None;
                block_opened_at = None;
            } else if keep {
                let was = paras.len();
                if line.trim().is_empty() {
                    // **A blank line inside a block is content, not a paragraph
                    // break.**  Org agrees: a block is one element, and what is
                    // between its markers is its body.
                    //
                    // Letting `add_line` end the paragraph split a block in two,
                    // and each half then kept only the marker on its own side --
                    // so a quote of two paragraphs answered as one passage
                    // opening `#+begin_quote' and never closing it, and another
                    // closing a block that never opened.  Measured: 3..33 and
                    // 35..65 on a 60-line quote whose markers are lines 3 and 65.
                    //
                    // One paragraph instead, so packing cannot divide it: the
                    // packers work paragraph by paragraph, and the only thing
                    // that cuts inside one is `hard_split', whose remnants carry
                    // the whole paragraph's span and therefore the whole block.
                    if open {
                        if let Some(p) = paras.last_mut() {
                            p.text.push('\n');
                            p.end = n;
                        }
                    }
                } else {
                    add_line(&mut paras, &mut open, n, line);
                }
                // A new paragraph, so this is the block's first body line: give
                // it the marker.  A paragraph already open swallowed the body
                // instead, and started before the marker anyway.
                if let (Some(marker), true) = (block_opened_at, paras.len() > was) {
                    if let Some(p) = paras.last_mut() {
                        p.start = marker;
                    }
                    // Cleared only once it has been *used*.  Clearing it after
                    // every line lost the marker for a body whose first line is
                    // blank -- `add_line` opens no paragraph for one, so there
                    // was nothing yet to give it to.
                    block_opened_at = None;
                }
            } else if let Some(i) = stands_for {
                // Dropped body: the placeholder standing for it grows instead.
                paras[i].end = n;
            }
            continue;
        }
        if let Some(rest) = strip_prefix_ci(trimmed, "#+begin_") {
            let mut words = rest.split_whitespace();
            let kind = words.next().unwrap_or("").to_ascii_lowercase();
            let arg = words.next().unwrap_or("");
            let p = cfg.blocks.of(&kind);
            in_block = Some(match target {
                Target::Lexical => p.lexical,
                Target::Semantic => p.semantic == InSemantic::Body(true),
            });
            // Only for a *kept* body: a dropped one is stood for by a
            // placeholder added below, which already starts at this line.
            block_opened_at = in_block.filter(|keep| *keep).map(|_| n);
            stands_for = None;
            if target == Target::Semantic && matches!(p.semantic, InSemantic::Marker(_)) {
                add_line(&mut paras, &mut open, n, &placeholder(&kind, arg));
                stands_for = Some(paras.len() - 1);
            }
            continue;
        }

        // A `#+RESULTS:` header, or a run of fixed-width lines, which org treats
        // as literal exactly as an example block is.
        let fixed = trimmed == ":" || trimmed.starts_with(": ");
        if let Some(rest) = strip_prefix_ci(trimmed, "#+results:") {
            let _ = rest;
            let p = cfg.blocks.results;
            let keep = match target {
                Target::Lexical => p.lexical,
                Target::Semantic => p.semantic == InSemantic::Body(true),
            };
            stands_for = None;
            if target == Target::Semantic && matches!(p.semantic, InSemantic::Marker(_)) {
                add_line(&mut paras, &mut open, n, &placeholder("results", ""));
                stands_for = Some(paras.len() - 1);
            }
            literal_run = Some(keep);
            continue;
        }
        if fixed {
            let p = if literal_run.is_some() { cfg.blocks.results } else { cfg.blocks.example };
            let keep = literal_run.unwrap_or(match target {
                Target::Lexical => p.lexical,
                Target::Semantic => p.semantic == InSemantic::Body(true),
            });
            if literal_run.is_none() {
                stands_for = None;
                if target == Target::Semantic && matches!(p.semantic, InSemantic::Marker(_)) {
                    // Once for the run, not once per line.
                    add_line(&mut paras, &mut open, n, &placeholder("example", ""));
                    stands_for = Some(paras.len() - 1);
                }
                literal_run = Some(keep);
            }
            if keep {
                add_line(&mut paras, &mut open, n, line);
            } else if let Some(i) = stands_for {
                paras[i].end = n;
            }
            continue;
        }
        literal_run = None;
        stands_for = None;

        // Other keywords, drawer ends and comments are markup, not prose.
        if trimmed.starts_with("#+") || trimmed.starts_with("# ") || trimmed == ":END:" {
            continue;
        }

        add_line(&mut paras, &mut open, n, line);
    }
    flush(
        &mut chunks,
        &paras,
        &stack,
        &tag_stack,
        &todo_stack,
        &prio_stack,
        &title,
        &file_tags,
        &cur_id,
        cur_line,
        &cur_lang,
        true,
    );

    // Classification is deferred to here so it sees the note's prose rather than
    // its markup: drawers, keywords and `#+begin_src` are largely ASCII and
    // would pull every note towards English.  Only chunks that took the default
    // are replaced — an explicit `# ltex: language=…` always wins.
    if let Some(lang) = lang.as_deref().map(|l| l.cfg).filter(|c| c.detects()) {
        let undeclared = lang.undeclared();
        let prose: Vec<&str> =
            chunks.iter().filter(|c| c.lang == undeclared).map(|c| c.text.as_str()).collect();
        if !prose.is_empty() {
            let detected = detect_lang(&prose.join("\n"), &lang.candidates());
            for c in chunks.iter_mut().filter(|c| c.lang == undeclared) {
                c.lang = detected.clone();
            }
        }
    }
    chunks
}

fn heading_level(line: &str) -> Option<usize> {
    let stars = line.bytes().take_while(|b| *b == b'*').count();
    if stars > 0 && line.as_bytes().get(stars) == Some(&b' ') {
        Some(stars)
    } else {
        None
    }
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    // `get` rather than a slice: the notes are full of em-dashes and arrows, and
    // a byte index that lands inside one would panic on a plain `s[..n]`.
    let head = s.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix).then(|| &s[prefix.len()..])
}

/// How a passage's size is judged: the unit, and what rides in front of it.
///
/// The prefix is the model's own — `passage: ` for E5, nothing for BGE — and it
/// is part of the string that gets embedded, so it is part of the budget. It
/// used to be missing from the arithmetic, covered by a constant 4 that also
/// stood in for the newline and for tokenization not being additive. That number
/// happened to work because measuring the heading and the body separately counts
/// a `[CLS]`/`[SEP]` pair twice, over-counting by 2 and offsetting most of it —
/// two errors cancelling, with about six tokens of margin and no guarantee.
/// Measuring the real prelude needs neither.
struct Budget<'a> {
    measure: &'a dyn Fn(&str) -> usize,
    /// The model's own prefix, when this index prepends anything to the body at
    /// all.  `None` means it does not: tantivy indexes `Chunk::text` as it
    /// stands — the heading goes into its own field, not in front of the body —
    /// so nothing comes out of the lexical budget, where the heading used to.
    prefix: Option<&'a str>,
}

impl Budget<'_> {
    /// What precedes the body in the string this index stores.
    fn prelude(&self, heading: &str) -> String {
        match self.prefix {
            Some(p) => format!("{p}{heading}\n"),
            None => String::new(),
        }
    }
}

/// The string this chunk is embedded as, exactly: the model's prefix, the
/// heading it was measured under, the body.
///
/// One place, so a diagnostic can never report a different string from the one
/// the indexer sends — `tokens` did, and told you a note was 920 tokens after
/// the heading had already been cut down.
fn embedded_as(m: &Model, c: &Chunk) -> String {
    let h = c.embed_heading.as_deref().unwrap_or(&c.heading);
    format!("{}{}\n{}", m.passage, h, c.text)
}

/// Cut a heading path down until the body is left some room.
///
/// Only ever fires when the path alone would leave less than `MIN_ROOM`, which
/// takes a heading many times longer than anything real — the worst in a
/// 951-note vault is 52 tokens against a budget of 350. Without it the floor
/// applies and the chunk overruns the model, which truncates the *end*: the
/// body, all of it. Better to lose the tail of an absurd heading than the whole
/// passage underneath it.
///
/// Cut from the tail, keeping the front. A heading path reads outside-in
/// (`Note > Section > Subsection`), so the front carries which note this is,
/// and one component long enough to trigger this is long enough that its opening
/// words are what identify it. The ellipsis marks that something was dropped, so
/// an embedding built from it is not silently claiming to be the whole path.
///
/// Sized like `hard_split`: guess from this text's own characters-per-token,
/// then shrink until it actually fits.
fn fit_heading(heading: &str, budget: &Budget, limit: usize) -> Option<String> {
    let measure = budget.measure;
    let room_for_prelude = limit.saturating_sub(body_share(limit));
    if measure(&budget.prelude(heading)) <= room_for_prelude {
        return None;
    }
    let fits = |h: &str| measure(&budget.prelude(&format!("{h}…"))) <= room_for_prelude;
    let toks = measure(heading).max(1);
    let mut cut = ((room_for_prelude as f64 * heading.len() as f64 / toks as f64) as usize)
        .clamp(1, heading.len());
    loop {
        while cut > 1 && !heading.is_char_boundary(cut) {
            cut -= 1;
        }
        if cut <= 1 || fits(&heading[..cut]) {
            break;
        }
        cut = (cut * 9 / 10).max(1);
    }
    Some(format!("{}…", &heading[..cut]))
}

/// Add a kept line to the paragraph being built, or start a new one.
///
/// A blank line closes the current paragraph — the same boundary the old flat
/// buffer got from splitting on `\n\n`, but decided here where the line number
/// is still in hand.
fn add_line(paras: &mut Vec<Para>, open: &mut bool, n: usize, text: &str) {
    if text.trim().is_empty() {
        *open = false;
        return;
    }
    if *open {
        if let Some(p) = paras.last_mut() {
            p.text.push('\n');
            p.text.push_str(text);
            p.end = n;
            return;
        }
    }
    paras.push(Para { start: n, end: n, text: text.to_string() });
    *open = true;
}

/// A run of consecutive non-blank lines, and where it came from in the file.
///
/// The span is over the **raw** file, not over the filtered text: a source block
/// collapsed to `[src bash]` still spans its `#+begin_`…`#+end_`, so a preview
/// read from these lines shows the code the index deliberately does not carry.
/// The parser walks every line of the file and only declines to *keep* some, so
/// the numbers cost nothing to record — they are already in hand.
#[derive(Clone, Debug, PartialEq)]
struct Para {
    /// 1-based, inclusive, in the real file.
    start: usize,
    end: usize,
    text: String,
}

impl Para {
    /// A piece cut out of this paragraph — a `hard_split` remnant. It keeps the
    /// whole paragraph's span, since a cut inside one has nothing finer to name.
    fn piece(&self, text: &str) -> Piece {
        Piece { start: self.start, end: self.end, text: text.to_string() }
    }
}

/// One packed passage: the text that gets indexed, and the lines it came from.
///
/// Consecutive pieces may overlap, because `carry_over` deliberately restarts a
/// piece with its predecessor's last paragraph. The spans overlap with them, and
/// truthfully so — that text really is in both.
#[derive(Clone, Debug, PartialEq)]
struct Piece {
    start: usize,
    end: usize,
    text: String,
}

impl Piece {
    fn of(paras: &[&Para]) -> Piece {
        Piece {
            start: paras.first().map(|p| p.start).unwrap_or(1),
            end: paras.last().map(|p| p.end).unwrap_or(1),
            text: join(paras),
        }
    }
}

/// Begin each piece with the tail of the one before it, so an idea cut at a
/// boundary is embedded whole in at least one chunk.
///
/// Measured in paragraphs rather than characters.  A fixed character window —
/// org-db-v3 used 200 — would cut through the middle of a LaTeX display in
/// these notes, and half a display carries less meaning than none of it.
fn carry_over<'a, F>(prev: &[&'a Para], next: &'a Para, fits: F) -> Vec<&'a Para>
where
    F: Fn(&str) -> bool,
{
    // Not when the previous piece was a single paragraph: repeating it whole
    // would make that piece a subset of this one rather than a neighbour.
    if prev.len() > 1 {
        if let Some(&tail) = prev.last() {
            if fits(&format!("{}\n\n{}", tail.text, next.text)) {
                return vec![tail, next];
            }
        }
    }
    vec![next]
}

// --------------------------------------------------------------- measuring

/// BGE-small truncates at 512 tokens, and fastembed applies that silently
/// through `TruncationParams` — an over-long chunk simply loses its tail with
/// no error.  Characters are a poor proxy: this vault runs 3.15 chars/token
/// overall and about 2.0 in the LaTeX-heavy notes, so a 1500-char chunk can be
/// anywhere from 380 to 760 tokens.  Hence a real tokenized pass rather than a
/// character budget.
const TOKEN_LIMIT: usize = 512;

/// The body's guaranteed share of the budget, when a heading has to be cut.
///
/// Only ever consulted for a heading path too long to leave the passage room —
/// no real note reaches it. But where it does apply it decides how much of the
/// note survives: at 32 tokens a passage is barely a sentence, and a note with a
/// pathological heading would be chopped into dozens of them, each mostly
/// heading. 128 gives each one something to say.
///
/// Capped at half the budget, so a small budget is not swallowed whole: whatever
/// else happens, a heading may not take more than half of what the passage was
/// allowed. That also keeps this from dictating a minimum budget — a flat 128
/// would forbid any budget under 257.
const MIN_BODY: usize = 128;

/// What the body is guaranteed, under this budget.
fn body_share(limit: usize) -> usize {
    MIN_BODY.min(limit / 2).max(1)
}

fn n_tokens(tok: &tokenizers::Tokenizer, s: &str) -> usize {
    encoded_len(tok, s).unwrap_or(usize::MAX)
}

/// The number of tokens in `s`, special tokens included.
fn encoded_len(tok: &tokenizers::Tokenizer, s: &str) -> tokenizers::Result<usize> {
    let encodings = tok.encode(s, &tokenizers::EncodeOptions::default()).wait()?;
    Ok(encodings.first().map_or(0, |e| e.len()))
}

/// The lexical index's unit.  Characters, because it loads no tokenizer — that
/// is what keeps `index --lexical` to a second's work — and BM25 has no context
/// limit to be exact about anyway.
fn chars(s: &str) -> usize {
    s.len()
}

/// The word index's budget: characters, and nothing in front of the heading —
/// tantivy indexes the passage as it stands, with no model prefix.
const LEXICAL_BUDGET: Budget = Budget { measure: &chars, prefix: None };

/// Greedily pack paragraphs up to BUDGET, in whatever unit MEASURE counts, with
/// one paragraph of overlap between consecutive pieces; hard-split any single
/// paragraph that cannot fit on its own.
///
/// The only packer.  There used to be a second one working in characters, run
/// before this one, so a section could be cut twice on rules that knew nothing
/// of each other.
fn split_to_fit(paras: &[Para], measure: &dyn Fn(&str) -> usize, budget: usize) -> Vec<Piece> {
    let fits = |s: &str| measure(s) <= budget;
    let mut out: Vec<Piece> = Vec::new();
    let mut cur: Vec<&Para> = Vec::new();

    for para in paras {
        if !fits(&para.text) {
            // Nothing to overlap on: flush, then cut this paragraph to size.
            if !cur.is_empty() {
                out.push(Piece::of(&cur));
                cur.clear();
            }
            out.extend(hard_split(para, measure, budget));
            continue;
        }
        if cur.is_empty() {
            cur.push(para);
            continue;
        }
        if fits(&format!("{}\n\n{}", join(&cur), para.text)) {
            cur.push(para);
        } else {
            out.push(Piece::of(&cur));
            cur = carry_over(&cur, para, fits);
        }
    }
    if !cur.is_empty() {
        let last = Piece::of(&cur);
        if !last.text.trim().is_empty() {
            out.push(last);
        }
    }
    out
}

fn join(paras: &[&Para]) -> String {
    paras.iter().map(|p| p.text.as_str()).collect::<Vec<_>>().join("\n\n")
}

/// Last resort for a single paragraph over budget: cut on char boundaries,
/// sized from this text's own measured chars-per-token so the guess is close,
/// then verified and shrunk until it actually fits.
fn hard_split(para: &Para, measure: &dyn Fn(&str) -> usize, budget: usize) -> Vec<Piece> {
    let mut out = Vec::new();
    let mut rest = para.text.as_str();
    while !rest.is_empty() {
        let toks = measure(rest);
        if toks <= budget {
            out.push(para.piece(rest));
            break;
        }
        let ratio = rest.len() as f64 / toks.max(1) as f64;
        let mut cut = ((budget as f64 * ratio) as usize).clamp(1, rest.len());
        while cut > 1 && !rest.is_char_boundary(cut) {
            cut -= 1;
        }
        while cut > 1 && measure(&rest[..cut]) > budget {
            cut = (cut * 9 / 10).max(1);
            while cut > 1 && !rest.is_char_boundary(cut) {
                cut -= 1;
            }
        }
        out.push(para.piece(&rest[..cut]));
        rest = &rest[cut..];
    }
    out
}

// ----------------------------------------------------------------- embedding

/// Where the two downloaded things live: `fastembed/` for the embedding models,
/// `org-semantic/` for the language classifier.
///
/// **An environment variable and not a flag, deliberately.** This is a
/// machine-wide constant that must be the same for every invocation — the CLI's,
/// the editor's server's, a cron job's — and a flag is per-invocation: forget it
/// once and 2.24 GB is downloaded a second time into the default location, with
/// nothing failing. An environment variable is set in one place (a shell profile,
/// a launchd plist, `process-environment`) and cannot be half-applied. It is not
/// policy either: `Config` is hashed into every manifest, so a cache path there
/// would demand a reindex the first time someone moved their disk around.
///
/// `ORG_SEMANTIC_CACHE_HOME` **replaces `$XDG_CACHE_HOME`** rather than naming
/// either directory outright, so the layout under it is identical to the default
/// one and relocating is a `mv` of the two directories plus one `export`. It
/// exists at all because `$XDG_CACHE_HOME` moves *every* tool's cache, and the
/// thing a user wants off a small disk is these gigabytes and not their shell's
/// completion cache.
fn xdg_cache() -> PathBuf {
    std::env::var("ORG_SEMANTIC_CACHE_HOME")
        .or_else(|_| std::env::var("XDG_CACHE_HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into())).join(".cache")
        })
}

fn cache_dir() -> PathBuf {
    xdg_cache().join("fastembed")
}

fn model_with(
    which: EmbeddingModel,
    max_length: Option<usize>,
    coreml: bool,
) -> Result<TextEmbedding> {
    // fastembed's download bar is indicatif's, and indicatif draws on stderr.
    // Unconditionally on, that put a progress bar in the middle of a JSON-RPC
    // session; the flag is all fastembed exposes, so the choice is made here.
    let mut opts = TextInitOptions::new(which)
        .with_cache_dir(cache_dir())
        .with_show_download_progress(stderr_is_tty());
    if let Some(n) = max_length {
        opts = opts.with_max_length(n);
    }
    // CoreML is a macOS execution provider, and the `ort` feature that carries
    // it is asked for on macOS alone — see the note in Cargo.toml, where wanting
    // it everywhere broke the *link* on every other target.  So the call is
    // compiled where the provider exists, and refused where it does not, rather
    // than the flag quietly meaning nothing.
    #[cfg(target_os = "macos")]
    if coreml {
        opts = opts.with_execution_providers(vec![ort::ep::CoreML::default().build()]);
    }
    // Without a policy, ort selects an execution provider by itself, and on
    // macOS it selects CoreML. That made indexing 3.7 times slower.
    if !coreml {
        opts = opts.with_auto_device(fastembed::AutoDevicePolicy::PreferCPU);
    }
    #[cfg(not(target_os = "macos"))]
    if coreml {
        return Err(anyhow!("CoreML is a macOS execution provider, and this is not macOS"));
    }
    TextEmbedding::try_new(opts).map_err(|e| anyhow!("loading model: {e}"))
}

fn normalize(v: &mut [f32]) {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        for x in v.iter_mut() {
            *x /= norm;
        }
    }
}

// ------------------------------------------------------------------ commands

// ------------------------------------------------------------------ filters

/// Metadata predicates pulled out of a query string.
///
/// Kept separate from the free text for two reasons.  They constrain *which*
/// chunks are considered, which is meaningful for any retrieval method, whereas
/// text operators only mean something to a keyword index — so a lexical mode
/// added later applies the very same predicates.  And stripping them stops
/// query syntax reaching the embedder: `tag:work` in the embedded string would
/// have the model looking for notes *about* the words "tag" and "work".
#[derive(Default, Debug, PartialEq)]
struct Filters {
    /// All must be present: successive `tag:` terms narrow.
    tags: Vec<String>,
    not_tags: Vec<String>,
    /// Any may match: `dir:` names alternative subtrees to look in.
    dirs: Vec<String>,
    /// None may match.  **Every predicate negates**, and it is not symmetry for
    /// its own sake: a leading `-` was stripped from any of them and then only
    /// `tag` looked at it, so `-dir:archive` narrowed *to* the archive — the
    /// exact opposite of what was asked, silently.
    not_dirs: Vec<String>,
    todos: Vec<String>,
    not_todos: Vec<String>,
    /// Language codes; any may match.  `lang:de` matches `de-DE`, so a query
    /// need not know the regional variant a note declared.
    langs: Vec<String>,
    not_langs: Vec<String>,
    text: String,
}

/// The path with symlinks and `..` resolved, in the form other programs read.
///
/// On Windows `fs::canonicalize` returns a verbatim path, `\\?\C:\notes`.
/// Emacs does not read that prefix. It sees a network path, so a jump to a hit
/// opens a second buffer and asks whether the file changed on disk. Every
/// path that leaves this program comes through here.
fn canonical(p: &Path) -> io::Result<PathBuf> {
    let c = p.canonicalize()?;
    if cfg!(windows) {
        if let Some(plain) = c.to_str().and_then(without_verbatim) {
            return Ok(PathBuf::from(plain));
        }
    }
    Ok(c)
}

/// `\\?\C:\x` as `C:\x`, and `\\?\UNC\host\share` as `\\host\share`.
/// Any other verbatim path gives `None`, because it has no plain form.
fn without_verbatim(s: &str) -> Option<String> {
    let rest = s.strip_prefix(r"\\?\")?;
    if let Some(unc) = rest.strip_prefix(r"UNC\") {
        return Some(format!(r"\\{unc}"));
    }
    let b = rest.as_bytes();
    let drive = b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\';
    drive.then(|| rest.to_string())
}

/// `~` and `~/…` as the shell would, and everything else untouched.
///
/// Only the bare `~` form: `~other/…` is another user's home, which needs the
/// password database and has never been what anyone meant here.
fn expand_tilde(s: &str) -> String {
    let Some(rest) = s.strip_prefix('~') else { return s.to_string() };
    if !(rest.is_empty() || rest.starts_with('/')) {
        return s.to_string();
    }
    match std::env::var("HOME") {
        Ok(home) => format!("{home}{rest}"),
        Err(_) => s.to_string(),
    }
}

impl Filters {
    /// Rewrite every `dir:` value as a path relative to VAULT.
    ///
    /// **Emacs's rule, which is `expand-file-name`'s: a path is absolute when it
    /// begins with `/` or `~`, and relative otherwise.**  So `dir:notes` is inside
    /// the vault, `dir:/Users/me/notes/lab` is the same place spelled in full, and
    /// `dir:./lab` is `dir:lab` — accepted because a shell completes paths that
    /// way and it costs one `strip_prefix` to honour.
    ///
    /// The alternative — a leading `./` marking the relative case and bare words
    /// meaning absolute — was not chosen: it reads backwards to anyone who has
    /// used Emacs, and it makes the common case the decorated one.
    ///
    /// An absolute path **outside** the vault is an error rather than a filter
    /// that matches nothing.  Nothing under the vault can be under it, so leaving
    /// it to return no hits would say "nothing matched your search" when the truth
    /// is "that directory is not in this collection".
    fn relative_to(&mut self, vault: &Path) -> Result<()> {
        let root = canonical(vault).unwrap_or_else(|_| vault.to_path_buf());
        for d in self.dirs.iter_mut().chain(self.not_dirs.iter_mut()) {
            let expanded = expand_tilde(d);
            let p = Path::new(&expanded);
            if !p.is_absolute() {
                // `./lab` and `lab` name the same directory.
                *d = d.trim_start_matches("./").to_string();
                continue;
            }
            let abs = canonical(p).unwrap_or_else(|_| p.to_path_buf());
            let rel = abs.strip_prefix(&root).map_err(|_| {
                anyhow!(
                    "dir:{d} is not inside {} — an absolute dir: must name a directory of the vault",
                    root.display()
                )
            })?;
            *d = rel.to_string_lossy().into_owned();
        }
        Ok(())
    }

    fn is_empty(&self) -> bool {
        self.tags.is_empty()
            && self.not_tags.is_empty()
            && self.dirs.is_empty()
            && self.not_dirs.is_empty()
            && self.todos.is_empty()
            && self.not_todos.is_empty()
            && self.langs.is_empty()
            && self.not_langs.is_empty()
    }

    fn matches(&self, c: &Chunk) -> bool {
        if !self.tags.iter().all(|t| c.tags.iter().any(|x| x.eq_ignore_ascii_case(t))) {
            return false;
        }
        if self.not_tags.iter().any(|t| c.tags.iter().any(|x| x.eq_ignore_ascii_case(t))) {
            return false;
        }
        if !self.todos.is_empty()
            && !self
                .todos
                .iter()
                .any(|t| c.todo.as_deref().is_some_and(|x| x.eq_ignore_ascii_case(t)))
        {
            return false;
        }
        if self
            .not_todos
            .iter()
            .any(|t| c.todo.as_deref().is_some_and(|x| x.eq_ignore_ascii_case(t)))
        {
            return false;
        }
        if !self.dirs.is_empty() && !self.dirs.iter().any(|d| under(&c.path, d)) {
            return false;
        }
        if self.not_dirs.iter().any(|d| under(&c.path, d)) {
            return false;
        }
        // Matched the same way `lexical::search` matches it — through
        // `lang_matches`, on subtag boundaries — because a predicate over a field
        // both indexes hold must answer alike on both or a comparison between the
        // two rankings is one filtered against one that is not.
        if !self.langs.is_empty() && !self.langs.iter().any(|l| lang_matches(&c.lang, l)) {
            return false;
        }
        if self.not_langs.iter().any(|l| lang_matches(&c.lang, l)) {
            return false;
        }
        true
    }
}

/// Does a chunk's language answer to WANT?
///
/// Matched at subtag boundaries, so `lang:de` finds `de-DE` and `de-AT` while
/// `lang:de-DE` finds only the one.
fn lang_matches(c: &str, want: &str) -> bool {
    c.eq_ignore_ascii_case(want)
        || c.to_ascii_lowercase().starts_with(&format!("{}-", want.to_ascii_lowercase()))
}

/// Is PATH inside directory D?  Compared component-wise so that `dir:03 Lit`
/// does not match `03 Literature review/…`.
fn under(path: &str, d: &str) -> bool {
    let d = d.trim_end_matches('/');
    if d.is_empty() {
        return true;
    }
    path.strip_prefix(d).is_some_and(|r| r.starts_with('/'))
}

/// Split a query into predicates and free text.
///
/// Accepts `key:value`, `key:"value with spaces"` and a leading `-` to negate a
/// tag.  Anything unrecognised stays in the free text, so a colon inside an
/// ordinary word — a URL, a ratio — is never mistaken for a predicate.
fn parse_query(q: &str) -> Filters {
    const KEYS: [&str; 4] = ["tag", "dir", "todo", "lang"];
    let mut f = Filters::default();
    let mut text: Vec<String> = Vec::new();
    let mut rest = q.trim();

    while !rest.is_empty() {
        let (tok, tail) = next_token(rest);
        rest = tail;
        let (neg, body) = match tok.strip_prefix('-') {
            Some(b) => (true, b),
            None => (false, tok.as_str()),
        };
        match body.split_once(':') {
            Some((k, v)) if KEYS.contains(&k.to_ascii_lowercase().as_str()) && !v.is_empty() => {
                let v = v.trim_matches('"').to_string();
                match (k.to_ascii_lowercase().as_str(), neg) {
                    ("tag", true) => f.not_tags.push(v),
                    ("tag", false) => f.tags.push(v),
                    ("dir", true) => f.not_dirs.push(v),
                    ("dir", false) => f.dirs.push(v),
                    ("lang", true) => f.not_langs.push(v),
                    ("lang", false) => f.langs.push(v),
                    (_, true) => f.not_todos.push(v),
                    (_, false) => f.todos.push(v),
                }
            }
            _ => text.push(tok),
        }
    }
    f.text = text.join(" ");
    f
}

/// One whitespace-separated token, except that a quoted run counts as one —
/// including after a `key:`, so `dir:"03 Literature review"` survives.
fn next_token(s: &str) -> (String, &str) {
    let s = s.trim_start();
    let mut out = String::new();
    let mut in_quotes = false;
    for (i, c) in s.char_indices() {
        match c {
            '"' => {
                in_quotes = !in_quotes;
                out.push(c);
            }
            c if c.is_whitespace() && !in_quotes => return (out, &s[i..]),
            c => out.push(c),
        }
    }
    (out, "")
}

// ----------------------------------------------------------- lexical index

/// A tantivy index over the same chunks, for the exact-word matching
/// embeddings are poor at.
///
/// Derived, never authoritative: `chunks.json` is the source of truth, and this
/// can be discarded and rebuilt at any time.  A document therefore identifies
/// its chunk by `(path, ord)` rather than by position — chunk positions shift
/// whenever a note gains or loses a chunk, so a stored index would silently
/// point at the wrong text after any edit.
mod lexical {
    use super::{ancestor_dirs, Chunk, Filters};
    use anyhow::{anyhow, Result};
    use std::collections::HashMap;
    use std::path::Path;
    use tantivy::collector::TopDocs;
    use tantivy::query::{AllQuery, BooleanQuery, Occur, Query, QueryParser, TermQuery};
    use tantivy::schema::{
        Field, IndexRecordOption, Schema, TextFieldIndexing, TextOptions, Value, STORED, STRING,
        TEXT,
    };
    use tantivy::tokenizer::{
        AsciiFoldingFilter, Language, LowerCaser, RemoveLongFilter, SimpleTokenizer, Stemmer,
        TextAnalyzer,
    };
    use tantivy::{Index, IndexWriter, TantivyDocument, Term};

    /// How text is analysed before it is indexed.
    ///
    /// Baked into the index: querying with one analyzer against tokens produced
    /// by another fails silently, returning nothing rather than erroring.  It is
    /// therefore *derived from the chunks* — indexing and searching compute the
    /// same value independently — and stored beside the index so that a change
    /// is noticed and forces a rebuild.
    #[derive(Clone, PartialEq, Eq, Debug)]
    pub struct Analyzer {
        /// Primary subtags present in the vault, sorted: `["de", "en"]`.
        ///
        /// A field's analyzer is fixed and tantivy cannot detect a document's
        /// language, so each language gets its own body field and every chunk
        /// goes into exactly one — a partition, not a copy.  Nothing is indexed
        /// under a language it is not, and no chunk is scored twice.
        pub langs: Vec<String>,
        /// Fold accents, so `eleves` matches `élèves`.
        ///
        /// Off by default, and worth less than it looks for German: the German
        /// Snowball stemmer already strips umlauts, so `Worter` finds `Wörter`
        /// without it.  Where it earns its place is French, Spanish and
        /// Portuguese, whose stemmers keep accents — there `eleves` finds
        /// nothing until this is on.
        pub fold: bool,
    }

    /// Primary subtag of a language code: `de-DE` becomes `de`, so regional
    /// variants share one analyzer rather than splitting the index further.
    pub fn primary_subtag(code: &str) -> String {
        code.split(['-', '_']).next().unwrap_or(code).to_ascii_lowercase()
    }

    impl Analyzer {
        /// The analyzer an incremental update needs: everything PREVIOUS knew,
        /// plus any language the new chunks introduce.
        ///
        /// The set only ever grows.  A language that has left the corpus keeps
        /// an empty field, which costs nothing, whereas dropping it would change
        /// the schema and force a rebuild for no gain.
        pub fn widen(previous: Option<&Analyzer>, chunks: &[Chunk], fold: bool) -> Self {
            // No fallback to `en` on an empty chunk list: a run with nothing
            // stale would union it into an existing set, which reads as a
            // schema change and forces a rebuild that changes nothing.
            let mut langs: Vec<String> = chunks.iter().map(|c| primary_subtag(&c.lang)).collect();
            if let Some(p) = previous {
                langs.extend(p.langs.iter().cloned());
            }
            langs.sort();
            langs.dedup();
            if langs.is_empty() {
                langs.push("en".into());
            }
            Analyzer { langs, fold }
        }

        /// Identifies both the analyzer and the schema it was built for, and is
        /// stored beside the index.  `v2` is where the index became
        /// self-contained; bump it whenever the schema changes, so a stale index
        /// is discarded rather than opened against the wrong schema.  Bump it
        /// also when the indexed text changes: `v7` adds the heading path to
        /// the body, `v8` gives a note with only a title a passage, and `v9` is
        /// tantivy 0.27, which has a new stemmer library.
        pub fn key(&self) -> String {
            format!("v9 langs={} fold={}", self.langs.join("+"), self.fold)
        }

        /// Rebuild the analyzer from a stored key.  This is what lets the
        /// lexical index be searched without `chunks.json`: the languages come
        /// back from the index's own metadata rather than from the corpus.
        pub fn from_key(key: &str) -> Option<Self> {
            let rest = key.strip_prefix("v9 ")?;
            let (langs, fold) = rest.split_once(" fold=")?;
            Some(Analyzer {
                langs: langs.strip_prefix("langs=")?.split('+').map(String::from).collect(),
                fold: fold.trim().parse().ok()?,
            })
        }

        fn language(subtag: &str) -> Option<Language> {
            match subtag {
                "en" => Some(Language::English),
                "de" => Some(Language::German),
                "fr" => Some(Language::French),
                "it" => Some(Language::Italian),
                "es" => Some(Language::Spanish),
                "nl" => Some(Language::Dutch),
                "pt" => Some(Language::Portuguese),
                "ru" => Some(Language::Russian),
                "sv" => Some(Language::Swedish),
                "no" => Some(Language::Norwegian),
                "da" => Some(Language::Danish),
                "fi" => Some(Language::Finnish),
                _ => None,
            }
        }

        fn field_name(subtag: &str) -> String {
            format!("body_{subtag}")
        }

        /// A language Snowball does not cover still gets its own field; it is
        /// lower-cased but not stemmed, which is exact matching and perfectly
        /// usable.
        fn register(&self, index: &Index) -> Result<()> {
            for l in &self.langs {
                let mut b = TextAnalyzer::builder(SimpleTokenizer::default())
                    .filter(RemoveLongFilter::limit(40))
                    .filter(LowerCaser)
                    .dynamic();
                if self.fold {
                    b = b.filter_dynamic(AsciiFoldingFilter);
                }
                if let Some(lang) = Self::language(l) {
                    b = b.filter_dynamic(Stemmer::new(lang));
                }
                index.tokenizers().register(&Self::field_name(l), b.build());
            }
            Ok(())
        }
    }

    pub struct Fields {
        pub path: Field,
        pub ord: Field,
        /// One per language, paired with its primary subtag.
        pub bodies: Vec<(String, Field)>,
        pub title: Field,
        pub tags: Field,
        pub dirs: Field,
        pub todo: Field,
        pub lang: Field,
        /// The chunk itself, as JSON.  Stored rather than indexed: it is what
        /// makes a hit answerable without `chunks.json`, and one opaque field
        /// beats plumbing every display field through the schema twice.
        pub chunk: Field,
    }

    pub fn schema(a: &Analyzer) -> (Schema, Fields) {
        let mut b = Schema::builder();
        // STRING is indexed as one raw token; each body field goes through its
        // own language's analyzer.  Tags and directories must stay STRING, or
        // stemming would turn `physics` into `physic` and `tag:physics` would
        // stop matching.
        let path = b.add_text_field("path", STRING | STORED);
        let ord = b.add_u64_field("ord", tantivy::schema::INDEXED | STORED);
        let bodies = a
            .langs
            .iter()
            .map(|l| {
                let name = Analyzer::field_name(l);
                let opts = TextOptions::default().set_indexing_options(
                    TextFieldIndexing::default()
                        .set_tokenizer(&name)
                        .set_index_option(IndexRecordOption::WithFreqsAndPositions),
                );
                (l.clone(), b.add_text_field(&name, opts))
            })
            .collect();
        let f = Fields {
            path,
            ord,
            bodies,
            title: b.add_text_field("title", TEXT),
            tags: b.add_text_field("tags", STRING),
            dirs: b.add_text_field("dirs", STRING),
            todo: b.add_text_field("todo", STRING),
            lang: b.add_text_field("lang", STRING),
            chunk: b.add_text_field("chunk", STORED),
        };
        (b.build(), f)
    }

    fn dir_of(state: &Path) -> std::path::PathBuf {
        state.join("tantivy")
    }

    fn key_file(state: &Path) -> std::path::PathBuf {
        dir_of(state).join("analyzer.txt")
    }

    /// The analyzer the stored index was built with.  A plain file read, so it
    /// can be checked before opening the index — the caller must rebuild on a
    /// mismatch rather than let `open_or_create` discard an index nothing then
    /// refills.
    pub fn stored_key(state: &Path) -> Option<String> {
        std::fs::read_to_string(key_file(state)).ok()
    }

    fn open_or_create(state: &Path, a: &Analyzer) -> Result<(Index, Fields)> {
        let d = dir_of(state);
        // The schema depends on which languages exist, so a changed set means a
        // different schema.  Discard rather than try to open the old one: the
        // index is derived, and `sync` refills it.
        if d.exists() && std::fs::read_to_string(key_file(state)).ok().as_deref() != Some(&a.key())
        {
            let _ = std::fs::remove_dir_all(&d);
        }
        std::fs::create_dir_all(&d)?;
        let (schema, fields) = schema(a);
        let index = match Index::open_in_dir(&d) {
            Ok(i) => i,
            Err(_) => Index::create_in_dir(&d, schema)?,
        };
        a.register(&index)?;
        Ok((index, fields))
    }

    fn add(w: &IndexWriter, f: &Fields, c: &Chunk, ord: u64) -> Result<()> {
        let mut doc = TantivyDocument::default();
        doc.add_text(f.path, &c.path);
        doc.add_u64(f.ord, ord);
        // Exactly one body field: the chunk's own language.
        let want = primary_subtag(&c.lang);
        if let Some((_, fld)) = f.bodies.iter().find(|(l, _)| *l == want).or(f.bodies.first()) {
            // Include the heading text in the body so heading words are searchable.
            // The full heading path (e.g., "Note > Section > Subsection") is indexed
            // here, while only the first part goes to the title field.
            let heading_for_search = c.heading.replace(" > ", " ");
            doc.add_text(*fld, &heading_for_search);
            doc.add_text(*fld, &c.text);
        }
        doc.add_text(f.title, c.heading.split(" > ").next().unwrap_or(&c.heading));
        for t in &c.tags {
            doc.add_text(f.tags, t);
        }
        for d in ancestor_dirs(&c.path) {
            doc.add_text(f.dirs, &d);
        }
        if let Some(t) = &c.todo {
            doc.add_text(f.todo, t);
        }
        // Both the full code and its primary subtag, so a plain term query
        // answers `lang:de-DE` and `lang:de` alike — the same trick as the
        // ancestor chain in `dirs`.
        // Lower-cased on both sides: a STRING field is indexed raw, so `de-DE`
        // and a query for `de-de` would otherwise not meet.
        let full = c.lang.to_ascii_lowercase();
        doc.add_text(f.lang, &full);
        let primary = primary_subtag(&c.lang);
        if primary != full {
            doc.add_text(f.lang, &primary);
        }
        doc.add_text(f.chunk, serde_json::to_string(c)?);
        w.add_document(doc)?;
        Ok(())
    }

    /// Ordinal of each chunk within its own note, which with the path is a
    /// stable identity across edits elsewhere in the vault.
    fn ordinals(chunks: &[Chunk]) -> Vec<u64> {
        let mut seen: HashMap<&str, u64> = HashMap::new();
        chunks
            .iter()
            .map(|c| {
                let n = seen.entry(c.path.as_str()).or_insert(0);
                let ord = *n;
                *n += 1;
                ord
            })
            .collect()
    }

    /// Replace the documents of CHANGED and DROPPED notes, or rebuild
    /// everything when FULL.
    ///
    /// CHUNKS holds only the notes being written — a note's documents are
    /// deleted by path and re-added, so nothing else has to be present.
    pub fn sync(
        state: &Path,
        chunks: &[Chunk],
        dropped: &[String],
        full: bool,
        a: &Analyzer,
    ) -> Result<()> {
        let (index, f) = open_or_create(state, a)?;
        let mut w: IndexWriter = index.writer(50_000_000)?;
        if full {
            w.delete_all_documents()?;
        } else {
            // A note is replaced wholesale: its old documents go, its new ones
            // arrive.  Deleting by path covers a note whose chunk count shrank.
            let mut paths: Vec<&str> = chunks.iter().map(|c| c.path.as_str()).collect();
            paths.extend(dropped.iter().map(String::as_str));
            paths.sort_unstable();
            paths.dedup();
            for p in paths {
                w.delete_term(Term::from_field_text(f.path, p));
            }
        }
        let ords = ordinals(chunks);
        for (i, c) in chunks.iter().enumerate() {
            add(&w, &f, c, ords[i])?;
        }
        w.commit()?;
        std::fs::write(key_file(state), a.key())?;
        Ok(())
    }

    /// Number of live documents.  Used by the tests to assert that a note's
    /// old documents really went away.
    #[cfg(test)]
    pub fn doc_count(state: &Path, a: &Analyzer) -> Result<u64> {
        let (index, _) = open_or_create(state, a)?;
        Ok(index.reader()?.searcher().num_docs())
    }

    /// Search, returning the matching chunks themselves — the index carries
    /// everything a hit needs, so no chunk table has to be loaded alongside.
    pub fn search(
        state: &Path,
        f: &Filters,
        limit: usize,
        conjunction: bool,
        a: &Analyzer,
    ) -> Result<Vec<(f32, Chunk)>> {
        let (index, fl) = open_or_create(state, a)?;
        let searcher = index.reader()?.searcher();

        let mut clauses: Vec<(Occur, Box<dyn Query>)> = Vec::new();
        let term = |field, v: &str| -> Box<dyn Query> {
            Box::new(TermQuery::new(Term::from_field_text(field, v), IndexRecordOption::Basic))
        };
        for t in &f.tags {
            clauses.push((Occur::Must, term(fl.tags, t)));
        }
        for t in &f.not_tags {
            clauses.push((Occur::MustNot, term(fl.tags, t)));
        }
        for t in &f.todos {
            clauses.push((Occur::Must, term(fl.todo, t)));
        }
        for t in &f.not_todos {
            clauses.push((Occur::MustNot, term(fl.todo, t)));
        }
        if !f.langs.is_empty() {
            let any: Vec<(Occur, Box<dyn Query>)> = f
                .langs
                .iter()
                .map(|l| (Occur::Should, term(fl.lang, &l.to_ascii_lowercase())))
                .collect();
            clauses.push((Occur::Must, Box::new(BooleanQuery::new(any))));
        }
        for l in &f.not_langs {
            clauses.push((Occur::MustNot, term(fl.lang, &l.to_ascii_lowercase())));
        }
        if !f.dirs.is_empty() {
            let any: Vec<(Occur, Box<dyn Query>)> = f
                .dirs
                .iter()
                .map(|d| (Occur::Should, term(fl.dirs, d.trim_end_matches('/'))))
                .collect();
            clauses.push((Occur::Must, Box::new(BooleanQuery::new(any))));
        }
        // Each on its own, and `MustNot` rather than a negated `Should` group:
        // the ancestor chain is indexed per chunk, so excluding a parent
        // excludes everything under it without naming the children.
        for d in &f.not_dirs {
            clauses.push((Occur::MustNot, term(fl.dirs, d.trim_end_matches('/'))));
        }
        if !f.text.trim().is_empty() {
            // Every body field: a query's own language is unknown and too short
            // to classify, so each language's clause matches its own documents.
            let mut fields: Vec<Field> = fl.bodies.iter().map(|(_, f)| *f).collect();
            fields.push(fl.title);
            let mut qp = QueryParser::for_index(&index, fields);
            qp.set_field_boost(fl.title, 2.0);
            // All terms required by default.  tantivy's own default is OR,
            // which for "Rabi oscillations" ranks anything merely containing
            // "oscillations"; `--any` restores it.  There is no unset, so this
            // is a branch rather than an assignment.
            if conjunction {
                qp.set_conjunction_by_default();
            }
            clauses.push((Occur::Must, qp.parse_query(&f.text)?));
        }
        if clauses.is_empty() {
            return Err(anyhow!("nothing to search for"));
        }
        // **A query of nothing but exclusions needs something to exclude from.**
        // tantivy has no implicit universe: a boolean of `MustNot` alone matches
        // no document, so `-todo:DONE` on its own answered with nothing where
        // the semantic side answered with everything that is not done -- the two
        // rankings disagreeing about the same predicate, which is the one thing
        // a shared predicate must never do.
        if !clauses.iter().any(|(occur, _)| matches!(occur, Occur::Must | Occur::Should)) {
            clauses.push((Occur::Must, Box::new(AllQuery)));
        }

        let query = BooleanQuery::new(clauses);
        let hits = searcher.search(&query, &TopDocs::with_limit(limit).order_by_score())?;
        let mut out = Vec::with_capacity(hits.len());
        for (score, addr) in hits {
            let doc: TantivyDocument = searcher.doc(addr)?;
            if let Some(json) = doc.get_first(fl.chunk).and_then(|v| v.as_str()) {
                out.push((score, serde_json::from_str(json)?));
            }
        }
        Ok(out)
    }
}

/// Every directory a note sits under, relative to the vault root, so `dir:x`
/// matches a whole subtree by exact token rather than needing a prefix query.
fn ancestor_dirs(path: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut acc = String::new();
    let parts: Vec<&str> = path.split('/').collect();
    for p in &parts[..parts.len().saturating_sub(1)] {
        if !acc.is_empty() {
            acc.push('/');
        }
        acc.push_str(p);
        out.push(acc.clone());
    }
    out
}

// ------------------------------------------------------------ index on disk

/// Bumped when the on-disk layout changes, so a stale index is rebuilt rather
/// than misread.
///
/// v9 did not change the *shape* of a chunk, which is the usual reason to bump
/// this, and that is exactly why it had to: `Chunk::lang` was already a field and
/// the semantic index wrote it empty, so a v8 index parses perfectly and answers
/// every `lang:` query with nothing. A rebuild is the only thing that fills it,
/// and this is what asks for one.
const INDEX_VERSION: u32 = 12;

/// Modification time and size, as a cheap pre-filter.  Deliberately not the
/// authority on whether a note changed: `git checkout`, a sync or `touch` all
/// move mtime without touching content, and re-embedding on that would be
/// wasted work.  A stamp that *matches* is trusted to mean unchanged; a stamp
/// that differs only means "read this one and hash it".
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
struct Stamp {
    mtime_ns: u64,
    size: u64,
}

fn stamp_of(p: &Path) -> Option<Stamp> {
    let m = fs::metadata(p).ok()?;
    let t = m.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(Stamp { mtime_ns: t.as_nanos() as u64, size: m.len() })
}

#[derive(Serialize, Deserialize)]
struct Manifest {
    version: u32,
    /// Hash of the normalized `Config` this index was built under.
    #[serde(default)]
    config: u64,
    /// Hash of the exclusion rules this index was built under.
    ///
    /// Zero means nothing was excluded, so a manifest written before this
    /// field existed reads correctly rather than reporting a change.
    #[serde(default)]
    exclude: u64,
    /// Recorded so that changing the embedding model invalidates every vector.
    /// Vectors from two different models are not comparable, and mixing them
    /// silently degrades every search rather than failing.
    model: String,
    dim: usize,
    /// Absolute note path to a hash of its bytes.  Content rather than mtime:
    /// this tree lives in Google Drive and under git, both of which rewrite
    /// timestamps on files whose content never changed.
    files: std::collections::BTreeMap<String, u64>,
    /// Absent from indexes written before stamps existed, in which case every
    /// file is verified by hash once and stamped on the way through — so the
    /// upgrade costs one scan rather than a rebuild.
    #[serde(default)]
    stamps: std::collections::BTreeMap<String, Stamp>,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// FNV-1a over exactly what gets embedded — the heading path, a newline, and
/// the body — so that a passage can be recognised across an edit to the note
/// around it.
///
/// One pass over the two halves rather than over their concatenation: looking
/// up every chunk of a large note would otherwise allocate a copy of it.
///
/// Only ever a *lookup* key.  A hit is confirmed by comparing the strings
/// themselves, so a collision costs a needless comparison rather than the wrong
/// vector.
fn chunk_key(heading: &str, text: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in heading.bytes().chain(std::iter::once(b'\n')).chain(text.bytes()) {
        h ^= b as u64;
        h = h.wrapping_mul(0x1000_0000_01b3);
    }
    h
}

/// FNV-1a. Written out rather than taken from `DefaultHasher`, whose values are
/// explicitly not stable across Rust releases — a toolchain upgrade would
/// silently invalidate every hash and force a full reindex.
fn content_hash(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x1000_0000_01b3);
    }
    h
}

struct LoadedIndex {
    chunks: Vec<Chunk>,
    vectors: Vec<f32>,
    /// The exclusion rules it was built under, so a run can tell whether they
    /// have moved even when no note has.
    exclude: u64,
    files: std::collections::BTreeMap<String, u64>,
    stamps: std::collections::BTreeMap<String, Stamp>,
    by_path: std::collections::HashMap<String, Vec<usize>>,
}

/// Read a model's chunk table, refusing one written under another layout.
///
/// `load_index` guards the *indexing* path; this guards the searching ones,
/// which used to parse `chunks.json` straight and, after a field was renamed,
/// failed with `missing field \`heading_line\`` — true, and useless. A format
/// change should say it is one.
fn read_chunks(dir: &Path, m: &Model) -> Result<(Vec<Chunk>, u64)> {
    let manifest: Manifest = stored_hash(&dir.join("manifest.json")).ok_or_else(|| {
        fault(
            "no-index",
            serde_json::json!({ "target": "semantic", "remedy": "index" }),
            format!("no index in {} — build one first", dir.display()),
        )
    })?;
    if manifest.version != INDEX_VERSION {
        // No flag named here: `--full` is a CLI spelling, and this is also read
        // by an editor whose user has no command line to type it on.  The
        // machine form of the remedy rides in `data`.
        return Err(fault(
            "index-layout",
            serde_json::json!({ "target": "semantic", "found": manifest.version,
                                "expected": INDEX_VERSION, "remedy": "reindex-full" }),
            format!(
                "the index in {} was written under layout v{} and this is v{INDEX_VERSION} — \
                 rebuild it from scratch",
                dir.display(),
                manifest.version
            ),
        ));
    }
    if manifest.model != m.name || manifest.dim != m.dim {
        return Err(anyhow!(
            "the index in {} belongs to {} ({}d), not {} ({}d)",
            dir.display(),
            manifest.model,
            manifest.dim,
            m.name,
            m.dim
        ));
    }
    Ok((serde_json::from_slice(&fs::read(dir.join("chunks.json"))?)?, manifest.exclude))
}

/// `chunks.json` and `vectors.f32` are positionally coupled, so a length
/// mismatch means every answer would name the wrong note.  Reported the same way
/// from both readers rather than phrased twice.
fn corrupt_index(chunks: usize, vectors: usize) -> anyhow::Error {
    fault(
        "index-corrupt",
        serde_json::json!({ "target": "semantic", "chunks": chunks, "vectors": vectors,
                            "remedy": "reindex-full" }),
        format!("index is inconsistent: {vectors} vectors for {chunks} chunks"),
    )
}

/// What an index run produced: the chunk table and the vectors that pair with it
/// **by position**.
///
/// Handed back by `cmd_index` so a resident caller can adopt what it just built
/// rather than read back what it just wrote — on the reference vault, a 2.4 MB
/// chunk table to re-parse and 10 MB of vectors to re-read, both of which it was
/// still holding.
struct Built {
    chunks: Vec<Chunk>,
    vectors: Vec<f32>,
    /// The exclusion rules this index was built under, as a hash.
    exclude: u64,
}

/// A semantic index as something *searches* it: what was built, plus the noise
/// floor derived from the vectors.
///
/// Constructed complete and adopted whole.  Nothing here edits one in place,
/// which is what keeps a half-updated index from ever being observable — the two
/// constructors are the two ways an index comes into existence: read from disk,
/// or handed over by the run that built it.
struct Index {
    chunks: Vec<Chunk>,
    vectors: Vec<f32>,
    /// `None` for an index too small to sample a floor from.
    baseline: Option<Baseline>,
    /// The exclusion rules this index was built under, as a hash.
    ///
    /// Kept here rather than read per query: it cannot change for the life of
    /// this index, and re-reading the manifest would parse the per-note maps
    /// again on every keystroke. What must be read per query is the file, not
    /// this.
    exclude: u64,
}

impl Index {
    /// The one reader for the searching paths, the CLI's and the server's alike.
    ///
    /// There were three — `cmd_search`, `Server::semantic` and `Server::refresh`
    /// each decoded the pair for itself — and the third had lost the length
    /// check, so a torn file installed a mispaired cache in silence.  A guard
    /// that has to be repeated is a guard that will be forgotten.
    fn read(dir: &Path, m: &Model) -> Result<Index> {
        let (chunks, exclude) = read_chunks(dir, m)?;
        let raw = fs::read(dir.join("vectors.f32"))?;
        if raw.len() != chunks.len() * m.dim * 4 {
            return Err(corrupt_index(chunks.len(), raw.len() / (m.dim * 4)));
        }
        let vectors: Vec<f32> =
            raw.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
        Ok(Index::of(Built { chunks, vectors, exclude }, m.dim))
    }

    /// Adopt what a run just built.  The baseline is derived here rather than
    /// carried out of the indexer, which has no use for one and would spend
    /// ~37 ms computing it.
    fn of(b: Built, dim: usize) -> Index {
        let baseline = Baseline::of(&b.vectors, dim);
        Index { chunks: b.chunks, vectors: b.vectors, baseline, exclude: b.exclude }
    }
}

/// Read a previous index, or `None` when there is none, when it was written by
/// a different model or layout, or when its two halves disagree.
///
/// The last case is the one worth being strict about: `chunks.json` and
/// `vectors.f32` are positionally coupled, so a mismatch does not fail loudly —
/// it silently returns the wrong note for every query.
fn load_index(dir: &Path, m: &Model, j: &mut Journal) -> Option<LoadedIndex> {
    let manifest: Manifest =
        serde_json::from_slice(&fs::read(dir.join("manifest.json")).ok()?).ok()?;
    // A different model's vectors are not comparable with this one's, and a
    // different dimension cannot even be read, so either means a full rebuild.
    if manifest.version != INDEX_VERSION || manifest.model != m.name || manifest.dim != m.dim {
        j.remark(Remark::new(
            "index-rebuilt",
            format!(
                "existing index was built with {} ({}d); rebuilding for {} ({}d)",
                manifest.model, manifest.dim, m.name, m.dim
            ),
        ));
        return None;
    }
    let chunks: Vec<Chunk> =
        serde_json::from_slice(&fs::read(dir.join("chunks.json")).ok()?).ok()?;
    let raw = fs::read(dir.join("vectors.f32")).ok()?;
    if raw.len() != chunks.len() * m.dim * 4 {
        j.remark(Remark::new(
            "index-rebuilt",
            format!(
                "index is inconsistent ({} chunks, {} vectors); rebuilding from scratch",
                chunks.len(),
                raw.len() / (m.dim * 4)
            ),
        ));
        return None;
    }
    let vectors: Vec<f32> = raw.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
    let mut by_path: std::collections::HashMap<String, Vec<usize>> = Default::default();
    for (i, c) in chunks.iter().enumerate() {
        by_path.entry(c.path.clone()).or_default().push(i);
    }
    Some(LoadedIndex {
        chunks,
        vectors,
        exclude: manifest.exclude,
        files: manifest.files,
        stamps: manifest.stamps,
        by_path,
    })
}

/// Write an index, replacing the previous one at a single commit point.
///
/// **The manifest is the commit: while it is absent there is no index.** Every
/// reader already says exactly that, so nothing new has to learn the rule —
/// `read_chunks` raises `no-index`, `load_index` returns `None`, `built_models`
/// filters on the file being there.  The swap therefore happens with the
/// manifest out of the way, and the run is committed by putting it back.
///
/// This was three bare writes in place, which left a window holding *new vectors
/// against an old chunk table*.  The two are coupled by position, so when the
/// chunk count happens to be unchanged — a note edited without gaining or losing
/// a passage — the length check cannot see the mismatch, and every query the
/// index answers from those chunks names the wrong note.  A crash mid-swap now
/// costs a rebuild, which is loud and recoverable, and can never cost a
/// mispairing, which is neither.
///
/// No fsync.  This makes the *process* dying safe, which is the case that
/// happens; surviving power loss would mean syncing the files and the directory,
/// for derived data whose loss costs one `index --full`.
#[allow(clippy::too_many_arguments)]
fn save_index(
    dir: &Path,
    m: &Model,
    cfg: &Config,
    exclude: u64,
    chunks: &[Chunk],
    vectors: &[f32],
    files: std::collections::BTreeMap<String, u64>,
    stamps: std::collections::BTreeMap<String, Stamp>,
) -> Result<usize> {
    fs::create_dir_all(dir)?;
    let mut bytes = Vec::with_capacity(vectors.len() * 4);
    for x in vectors {
        bytes.extend_from_slice(&x.to_le_bytes());
    }
    // Serialised before anything on disk is disturbed: a failure here must cost
    // the run, never the index that is already sitting there.
    let table = serde_json::to_vec(chunks)?;
    let manifest = serde_json::to_vec(&Manifest {
        version: INDEX_VERSION,
        config: cfg.hash_for(Target::Semantic),
        exclude,
        model: m.name.into(),
        dim: m.dim,
        files,
        stamps,
    })?;

    let staged = |name: &str| dir.join(format!("{name}.new"));
    fs::write(staged("vectors.f32"), &bytes)?;
    fs::write(staged("chunks.json"), &table)?;
    // The index ceases to exist here …
    let _ = fs::remove_file(dir.join("manifest.json"));
    fs::rename(staged("vectors.f32"), dir.join("vectors.f32"))?;
    fs::rename(staged("chunks.json"), dir.join("chunks.json"))?;
    fs::write(staged("manifest.json"), &manifest)?;
    // … and exists again here, whole.
    fs::rename(staged("manifest.json"), dir.join("manifest.json"))?;
    Ok(bytes.len())
}

/// Where one model's semantic index lives.
///
/// A directory per model, each holding a complete `chunks.json` +
/// `vectors.f32` + `manifest.json`.  Self-contained rather than sharing one
/// chunk table, because a vector is paired to a chunk **by position**: a shared
/// table would silently go stale for every model not indexed in that run, and a
/// same-count-different-content mismatch is exactly what a length check cannot
/// catch.  The duplicated chunk table costs 6 MB against a 10–26 MB vector file,
/// and buys the ability to keep several models built and compare them without
/// re-embedding.
fn semantic_dir(vault: &Path, m: &Model) -> PathBuf {
    state_dir(vault).join("semantic").join(m.name)
}

/// Which models have a semantic index built for this vault.
fn built_models(vault: &Path) -> Vec<&'static Model> {
    MODELS.iter().filter(|m| semantic_dir(vault, m).join("manifest.json").exists()).collect()
}

fn state_dir(vault: &Path) -> PathBuf {
    vault.join(STATE_DIR)
}

/// What `.org-semantic-vault.json` may say about the vault it sits in.
///
/// Every field optional and merged over the defaults, so `{}` is legal and a
/// vault that says nothing is the ordinary case: the notes are the directory the
/// index sits in. Refusing unknown keys for the reason `Config` refuses them — a
/// misspelt setting that is silently ignored is worse than one that fails.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct VaultFile {
    /// The schema this was written for, so a newer one is refused by name rather
    /// than read as though every key it does not have were a default.
    version: Option<u32>,
    /// Where the notes are, if not here. Absolute, or relative to the vault.
    notes: Option<String>,
}

const VAULT_FILE: &str = ".org-semantic-vault.json";
const VAULT_VERSION: u32 = 1;

/// Where a vault says its notes are.
///
/// Beside the state directory rather than inside it, because the state
/// directory holds only what indexing can write again and this file cannot be
/// worked out from the notes at all.  Losing it with the cache used to make the
/// notes look empty, which the manual had to warn about.
fn vault_file(vault: &Path) -> PathBuf {
    vault.join(VAULT_FILE)
}

/// Refuse a file this tool used to keep inside the state directory.
///
/// These moved out because the state directory is a cache.  Reading the old
/// place as well would be a fallback nobody can see; ignoring it is worse,
/// because the settings in it silently stop applying and the run reports
/// success.  So it is named, once, with where it belongs now.
fn refuse_old_place(vault: &Path, was: &str, now: &str) -> Result<()> {
    let old = state_dir(vault).join(was);
    if !old.exists() {
        return Ok(());
    }
    Err(anyhow!(
        "{} is no longer read: that directory is a cache now, and this file is yours.\n\
         move it to {}",
        old.display(),
        vault.join(now).display()
    ))
}

/// Say when a vault has no notes, rather than writing an index of nothing.
///
/// Loud because it is otherwise invisible: the run succeeds, every search
/// answers with nothing, and nothing says why.  The case that makes it worth
/// having is a detached vault whose `vault.json` went with the rest of
/// `.org-semantic` — the defaults then say the notes are the placeholder
/// directory, which is empty, and "my vault went blank" is what that looks like
/// from outside.
fn report_empty(notes: &Path, files: &[PathBuf], target: &'static str, j: &mut Journal) {
    if files.is_empty() {
        let mut r = Remark::new("no-notes", format!("no .org files under {}", notes.display()));
        r.target = Some(target);
        j.remark(r);
    }
}

/// Say when notes have been left in a vault whose notes are elsewhere.
///
/// Silent otherwise, and it looks exactly like a chunking bug: the file is there,
/// it is never in a result, and nothing about the run mentions it.  Only the top
/// level, since a placeholder directory is allowed to hold whatever else its
/// owner keeps there — this is about the one mistake, which is putting a note
/// beside the index instead of in the notes.
fn report_stranded(vault: &Path, notes: &Path, target: &'static str, j: &mut Journal) {
    if notes == vault {
        return;
    }
    let Ok(entries) = fs::read_dir(vault) else { return };
    let stranded =
        entries.flatten().filter(|e| e.path().extension().is_some_and(|x| x == "org")).count();
    if stranded > 0 {
        let mut r = Remark::new(
            "notes-elsewhere",
            format!(
                "{stranded} .org file(s) in {} are not indexed: this vault's notes are {}",
                vault.display(),
                notes.display()
            ),
        );
        r.target = Some(target);
        j.remark(r);
    }
}

/// Where a vault's notes are: here, or wherever `vault.json` says.
///
/// **This is the only place that answers it**, and the split it describes is the
/// whole of the feature: a vault directory is where its *index* lives, and the
/// notes are inside it unless `.org-semantic-vault.json` names somewhere else.
/// So an index can sit outside a synced folder — or several can sit side by side
/// under one cache directory — while the vault stays the single path every
/// command already takes and the server already keys its caches by.
///
/// Nothing else about the format moves: `Chunk::path` and the manifest's stamps
/// stay relative to *this* answer, so an existing index is still read by the
/// binary that gains this and there is no version to bump.
///
/// A placeholder is not followed twice. Notes that are themselves a placeholder
/// would be a chain nobody asked for, and a cycle if the two named each other —
/// so it is an error, said in one sentence, rather than a loop.
fn notes_root(vault: &Path) -> Result<PathBuf> {
    refuse_old_place(vault, "vault.json", VAULT_FILE)?;
    let said = vault_file(vault);
    let Ok(bytes) = fs::read(&said) else { return Ok(vault.to_path_buf()) };
    let file: VaultFile =
        serde_json::from_slice(&bytes).with_context(|| format!("reading {}", said.display()))?;
    if let Some(v) = file.version {
        if v > VAULT_VERSION {
            return Err(anyhow!(
                "{} is version {v} and this org-semantic knows version {VAULT_VERSION} — \
                 update the binary, or say which keys it should read",
                said.display()
            ));
        }
    }
    let Some(notes) = file.notes else { return Ok(vault.to_path_buf()) };
    // `~` expanded before anything else looks at it: a literal `~/notes` would
    // otherwise be created as a directory called `~` wherever the process
    // happened to start, and indexed with a straight face.
    let expanded = expand_tilde(&notes);
    let path = Path::new(&expanded);
    let joined = if path.is_absolute() { path.to_path_buf() } else { vault.join(path) };
    // Normalised, because `../notes` is what a relative pointer looks like and
    // `…/state/../notes` is what every message and every `models` line would
    // otherwise print.  Canonicalising also makes `dir:` comparisons and the
    // client's own containment check agree with what is stored.
    let notes = canonical(&joined).unwrap_or(joined);
    if !notes.is_dir() {
        return Err(anyhow!(
            "{} names {} as the notes, and it is not a directory",
            said.display(),
            notes.display()
        ));
    }
    // One hop is about the indirection and not about the file.  A `vault.json`
    // in the notes root is legal and reserved: it is where settings of the
    // vault itself would be merged over the placeholder's, once there are any
    // to merge.  What is refused is a second *notes* key, which would be a
    // chain, or a cycle if the two named each other.
    let onward = vault_file(&notes);
    // Compared canonically, or `"notes": "."` reads as a vault naming somebody
    // else and is refused as a chain it is not.
    let elsewhere = canonical(vault).unwrap_or_else(|_| vault.to_path_buf()) != notes;
    if elsewhere {
        if let Ok(bytes) = fs::read(&onward) {
            let file: VaultFile = serde_json::from_slice(&bytes)
                .with_context(|| format!("reading {}", onward.display()))?;
            if file.notes.is_some() {
                return Err(anyhow!(
                    "{} names {}, which says where *its* notes are — one hop, not a chain",
                    said.display(),
                    notes.display()
                ));
            }
        }
    }
    Ok(notes)
}

/// What this process is resident in, in bytes, or `None` where we cannot ask.
///
/// The **total**, and the only figure here that covers the runtime: `ort` rc.13
/// exposes allocator *info* — device, type — and no usage reporting at all, so
/// ONNX's own arenas and weights cannot be asked about from inside. The earlier
/// figures for those (~103 MB of runtime, ~229 MB per model) came from
/// *subtraction across separate processes*, which is not a method available here.
/// So this is reported beside what can be counted exactly, and the difference is
/// left for the caller to take rather than attributed to something we did not
/// measure.
fn rss() -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
        let got = unsafe {
            libc::proc_pidinfo(
                std::process::id() as libc::c_int,
                libc::PROC_PIDTASKINFO,
                0,
                (&mut info as *mut libc::proc_taskinfo).cast(),
                size,
            )
        };
        (got == size).then_some(info.pti_resident_size)
    }
    #[cfg(target_os = "linux")]
    {
        // Second field of `statm` is resident pages.
        let statm = fs::read_to_string("/proc/self/statm").ok()?;
        let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
        Some(pages * 4096)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

/// Roughly what a chunk table costs on the heap, in bytes.
///
/// Summed rather than guessed at from the count, because chunks vary by an order
/// of magnitude — a two-line heading against a heading path with six levels. Uses
/// `capacity`, not `len`: what is *held* is the question, and `serde` leaves these
/// with whatever it allocated.
///
/// `text` is empty on anything read back — it is `#[serde(skip)]` — so it
/// contributes nothing here, and would contribute a great deal mid-run. That is
/// the one reason this is called an estimate rather than a measurement.
fn table_bytes(chunks: &[Chunk]) -> u64 {
    let own = std::mem::size_of_val(chunks);
    let heap: usize = chunks
        .iter()
        .map(|c| {
            c.path.capacity()
                + c.heading.capacity()
                + c.lang.capacity()
                + c.text.capacity()
                + c.id.as_ref().map_or(0, String::capacity)
                + c.todo.as_ref().map_or(0, String::capacity)
                + c.embed_heading.as_ref().map_or(0, String::capacity)
                + c.tags.capacity() * std::mem::size_of::<String>()
                + c.tags.iter().map(String::capacity).sum::<usize>()
        })
        .sum();
    (own + heap) as u64
}

/// An exclusive claim on a vault's index, for the length of a run — **across
/// processes**, which is the part nothing else covered.
///
/// `Server::run` already allows one run per vault, but only inside one process.
/// Nothing stopped `org-semantic index` on a command line from writing the same
/// index as an editor's resident server, and `save_index` stages both data files
/// at *fixed* paths, so two writers can interleave. Most interleavings are loud —
/// unequal counts trip `load_index`'s length check, a torn `chunks.json` will not
/// parse, and either way the answer is "no index" and a rebuild. One is not:
/// `chunks.json` from one run paired with `vectors.f32` from the other at **equal
/// chunk counts** answers every query from the wrong vectors and says nothing.
/// Editing a word in a note is enough to produce two runs of equal count.
///
/// The window is small — `save_index` is a few writes and renames over a few MB —
/// and eight deliberate collisions failed to hit it. This exists because the
/// consequence is silent, not because the odds are high.
///
/// The lexical side was already safe: tantivy takes its own lockfile, and says so
/// when it refuses. That is the precedent for doing it this way rather than the
/// invention of a new mechanism.
#[derive(Debug)]
struct Claim {
    path: PathBuf,
}

/// How old a lock with **no readable pid** must be before it is treated as
/// abandoned.
///
/// It covers a window of microseconds — a process killed between creating the file
/// and writing its pid into it — so it can afford to be generous, and being
/// generous is the point: stealing a lock from a live owner would produce exactly
/// the two-writer corruption this prevents, whereas waiting too long only costs
/// patience. Never consulted when the pid *is* readable.
const FORSAKEN_AFTER: std::time::Duration = std::time::Duration::from_secs(60);

/// Whether a lock file is dead, and may be taken over.
///
/// One function, because two answers to this question would drift apart, and the
/// two callers ask it for opposite reasons.  `Claim::on` asks in order to steal
/// the lock.  `Server::indexing` asks in order to report a run to a client.  A
/// reader that judged staleness differently from the taker would tell a client
/// that a vault is idle while the next `index` refuses it, or the reverse.
///
/// PATH need not exist; a lock that is gone is not held.
fn forsaken(path: &Path) -> bool {
    let Ok(text) = fs::read_to_string(path) else {
        // Unreadable covers "not there", which is the common case and means
        // nothing holds it.
        return true;
    };
    match text.trim().parse::<u32>().ok().filter(|&pid| pid != std::process::id()) {
        Some(pid) => !alive(pid),
        // No pid to ask about.  Either the owner died between creating the file
        // and writing to it — microseconds, but reachable — or something wrote
        // nonsense here.  Age tells those from a lock taken a moment ago, and it
        // is consulted *only* when the pid is unreadable, so a long run whose
        // owner is plainly alive is never second-guessed.
        None => fs::metadata(path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > FORSAKEN_AFTER),
    }
}

/// Whether anything, in any process, is indexing VAULT.
///
/// The lock is a writer's lock, and this is the only thing that reads it.  It is
/// how `indexing` on a reply covers a run in a shell, in a cron job, or in
/// another Emacs: those are separate processes with separate servers, and this
/// file is the only thing they share.
///
/// A `stat` and a short read per call, which a search can afford.
fn being_indexed(vault: &Path) -> bool {
    let path = state_dir(vault).join("index.lock");
    path.exists() && !forsaken(&path)
}

impl Claim {
    /// Take the claim, or say who holds it.
    ///
    /// `create_new` is `O_EXCL`, so the test and the take are one atomic step;
    /// checking existence first and then creating would race exactly the way this
    /// is meant to prevent.
    fn on(vault: &Path) -> Result<Claim> {
        let dir = state_dir(vault);
        fs::create_dir_all(&dir)?;
        let path = dir.join("index.lock");
        for attempt in 0..2 {
            match fs::OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(mut f) => {
                    // Whose it is, so a later run can tell a live owner from a
                    // corpse.  Best effort: an unwritable pid only costs the next
                    // run the benefit of the doubt.
                    let _ = write!(f, "{}", std::process::id());
                    return Ok(Claim { path });
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    let owner = fs::read_to_string(&path)
                        .ok()
                        .and_then(|s| s.trim().parse::<u32>().ok())
                        .filter(|&pid| pid != std::process::id());
                    // **Stale locks are routine, not exceptional**: Ctrl-C is the
                    // documented way to stop a run, and it leaves no chance to
                    // release anything.  So an owner that is gone must not wedge a
                    // vault.  The rule is `forsaken`, shared with the reader that
                    // reports a run to a client, so the two cannot disagree.
                    // One retry, and only having found this very file stale.
                    if attempt == 0 && forsaken(&path) {
                        let _ = fs::remove_file(&path);
                        continue;
                    }
                    return Err(fault(
                        "indexing",
                        serde_json::json!({ "remedy": "wait" }),
                        match owner {
                            Some(pid) => format!(
                                "another process (pid {pid}) is indexing this vault; \
                                 wait for it to finish"
                            ),
                            // Says where it is, so the one case that could wedge a
                            // vault is a file the user can delete rather than a
                            // mystery.
                            None => format!(
                                "this vault is already being indexed; wait for it to \
                                 finish, or remove {} if nothing is",
                                path.display()
                            ),
                        },
                    ));
                }
                Err(e) => return Err(e.into()),
            }
        }
        unreachable!("the loop returns on both outcomes of its second attempt")
    }
}

impl Drop for Claim {
    /// Released on every exit from a run, including a panic while unwinding —
    /// which is why this is a guard and not a pair of calls someone must remember
    /// to balance.
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Whether a process is still there to be waited for.
///
/// `kill(pid, 0)` sends nothing and reports whether it could have. `libc` is back
/// for this one call — it was dropped when the `SIGINT` handler went, and it is
/// still free, being in the tree by way of half the dependencies already.
///
/// Pid reuse could in principle make a dead owner look alive, which costs a
/// needless refusal and never a corrupt index. Erring that way round is the point.
#[cfg(unix)]
fn alive(pid: u32) -> bool {
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

/// Elsewhere, assume an existing lock is live: a needless wait, never a mix.
#[cfg(not(unix))]
fn alive(_pid: u32) -> bool {
    true
}

/// One note as a scan found it: new or changed, with its text already read.
struct Stale {
    path: String,
    text: String,
}

/// What a pass over the vault found, relative to what an index last recorded.
///
/// Both indexes use this against **their own** record of what they have seen, so
/// either can be brought up to date without the other having run.
struct Scan {
    hashes: std::collections::BTreeMap<String, u64>,
    stamps: std::collections::BTreeMap<String, Stamp>,
    /// Unchanged since that index last saw them.
    reuse: Vec<String>,
    /// New or changed, with their text.
    stale: Vec<Stale>,
    /// Recorded before, gone from disk now.
    dropped: Vec<String>,
    /// On disk but unreadable, with the reason.  Carried out rather than
    /// announced here: this is the one filesystem-only helper in the file, and
    /// the caller is the one that knows which index it is scanning for.
    unreadable: Vec<(String, String)>,
    by_stamp: usize,
    by_hash: usize,
    changed: usize,
    new: usize,
}

/// A note on disk that could not be read, so it is missing from the index the
/// caller is about to write.  Phrased once for the two paths that hit it.
fn unreadable_note(path: &str, why: &str) -> Remark {
    Remark::new("unreadable-file", format!("could not be read, so it is not indexed: {why}"))
        .at(path)
}

fn report_unreadable(scan: &Scan, j: &mut Journal) {
    for (path, why) in &scan.unreadable {
        j.remark(unreadable_note(path, why));
    }
}

/// The message a panic was raised with.  `panic!` with a literal carries a
/// `&str`, and with format arguments a `String`.
fn panicked(p: &Box<dyn std::any::Any + Send>) -> String {
    p.downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| p.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "no message".into())
}

/// Chunk one note, or give the reason it could not be chunked.  A panic in the
/// chunker is a bug.  It costs the note that caused it, not the whole run.
fn chunk_guarded(chunk: impl FnOnce() -> Vec<Chunk>) -> std::result::Result<Vec<Chunk>, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(chunk)).map_err(|p| panicked(&p))
}

/// A note the chunker failed on, so it is missing from the index.  The run
/// leaves it out of the manifest, so the next run tries it again.
fn unparsable_note(path: &str, why: &str) -> Remark {
    Remark::new(
        "unparsable-file",
        format!("could not be parsed, so it is not indexed (a bug in org-semantic): {why}"),
    )
    .at(path)
}

/// Report the notes the chunker failed on, and take them out of what the
/// manifest records.  A note with no hash and no stamp is new to the next run.
fn forget_unparsable(
    failed: &[(String, String)],
    hashes: &mut std::collections::BTreeMap<String, u64>,
    stamps: &mut std::collections::BTreeMap<String, Stamp>,
    j: &mut Journal,
) {
    for (path, why) in failed {
        hashes.remove(path);
        stamps.remove(path);
        j.remark(unparsable_note(path, why));
    }
}

/// What a previous run recorded about the notes it saw: a content hash and a
/// `(mtime, size)` stamp, each keyed by vault-relative path.  Borrowed from
/// whichever manifest the caller loaded, since the two indexes keep their own.
type Seen<'a> =
    (&'a std::collections::BTreeMap<String, u64>, &'a std::collections::BTreeMap<String, Stamp>);

/// Three outcomes per note, cheapest first: its stamp matches, so it is not even
/// read; its stamp moved but its bytes hash the same, so it is read and reused;
/// or it is genuinely new or changed, and the caller must redo its work.
/// Takes a journal to *report progress* and for nothing else — this is still the
/// one filesystem-only helper here, and the files it could not read still travel
/// out on `Scan::unreadable` for the caller to remark on, because the caller is
/// the one that knows which index it is scanning for.
fn scan_vault(
    notes: &Path,
    files: &[PathBuf],
    prev: Option<Seen<'_>>,
    rehash: bool,
    target: &'static str,
    j: &mut Journal,
    stop: &Cancel,
) -> Result<Scan> {
    let t0 = Instant::now();
    let mut sc = Scan {
        hashes: Default::default(),
        stamps: Default::default(),
        reuse: Vec::new(),
        stale: Vec::new(),
        dropped: Vec::new(),
        unreadable: Vec::new(),
        by_stamp: 0,
        by_hash: 0,
        changed: 0,
        new: 0,
    };

    for (i, f) in files.iter().enumerate() {
        stop.check()?;
        // At the top of the body: every path below can `continue`, and a
        // counter bumped at the bottom would under-report by exactly the number
        // of notes that did not change — nearly all of them, on the runs where
        // this is the whole of the wait.
        j.progress(
            &Progress::new(target, "scan", "files", i, t0.elapsed().as_secs_f64()).of(files.len()),
        );
        let path = rel_path(notes, f);
        let stamp = stamp_of(f);

        // Fast path: same mtime and size as when we last looked.
        if !rehash {
            if let (Some((files, stamps)), Some(st)) = (prev, stamp) {
                if stamps.get(&path) == Some(&st) {
                    if let Some(h) = files.get(&path) {
                        sc.hashes.insert(path.clone(), *h);
                        sc.stamps.insert(path.clone(), st);
                        sc.reuse.push(path);
                        sc.by_stamp += 1;
                        continue;
                    }
                }
            }
        }

        let text = match fs::read_to_string(f) {
            Ok(t) => t,
            Err(e) => {
                sc.unreadable.push((path.clone(), e.to_string()));
                continue;
            }
        };
        let hash = content_hash(text.as_bytes());
        sc.hashes.insert(path.clone(), hash);
        if let Some(st) = stamp {
            sc.stamps.insert(path.clone(), st);
        }

        match prev.and_then(|(files, _)| files.get(&path)) {
            // Timestamp moved, content did not: restamp and reuse the work.
            Some(h) if *h == hash => {
                sc.by_hash += 1;
                sc.reuse.push(path);
            }
            Some(_) => {
                sc.changed += 1;
                sc.stale.push(Stale { path, text });
            }
            None => {
                sc.new += 1;
                sc.stale.push(Stale { path, text });
            }
        }
    }

    j.progress(
        &Progress::new(target, "scan", "files", files.len(), t0.elapsed().as_secs_f64())
            .of(files.len())
            .last(),
    );
    j.progress_done();

    if let Some((files, _)) = prev {
        sc.dropped = files.keys().filter(|p| !sc.hashes.contains_key(*p)).cloned().collect();
    }
    Ok(sc)
}

/// What the lexical index has seen.  Kept apart from `manifest.json` on purpose:
/// the two indexes are updated by separate commands, so each needs its own idea
/// of which notes it is behind on.
#[derive(Serialize, Deserialize)]
struct LexManifest {
    /// The analyzer the index was built with; a change means a new schema.
    key: String,
    #[serde(default)]
    config: u64,
    /// Hash of the exclusion rules this index was built under. Zero means
    /// nothing was excluded, so an older manifest reads correctly.
    #[serde(default)]
    exclude: u64,
    files: std::collections::BTreeMap<String, u64>,
    #[serde(default)]
    stamps: std::collections::BTreeMap<String, Stamp>,
}

fn lex_manifest_path(dir: &Path) -> PathBuf {
    dir.join("lexical.json")
}

/// Write the lexical index's staleness record.
///
/// Its own function because there are two ways to reach it: a run that indexed
/// something, and a run that found nothing to index but stamps worth trusting
/// next time.  The second must not go through `lexical::sync`, which allocates a
/// 50 MB writer and takes a commit to change nothing.
///
/// No staging dance here, unlike `save_index`: the lexical index and this record
/// are not positionally paired, so a torn write costs a scan and not a wrong
/// answer — the record is only ever a claim about what is already in `tantivy/`,
/// and a missing or stale claim re-reads notes rather than mispairing them.
fn save_lex_manifest(dir: &Path, m: &LexManifest) -> Result<()> {
    fs::create_dir_all(dir)?;
    fs::write(lex_manifest_path(dir), serde_json::to_vec(m)?)?;
    Ok(())
}

/// Build or update the lexical index, and nothing else.
///
/// Deliberately free of the embedding model: no vectors, no tokenizer, no
/// 512-token re-splitting — that limit is what BGE can read in one go, and BM25
/// has no such bound.  Chunks here are therefore whole sections, which is why
/// this needs neither a download nor a GPU-shaped wait.
// Eight, one over clippy's threshold, and every one is a distinct input this
// needs: what to index, how thoroughly, under which policy, where to report, and
// when to stop.  A parameter object would group them by nothing better than
// arity — the one honest grouping, the per-run context (`j`, `stop`), is two
// fields and would read as ceremony.  Revisit if a ninth ever appears.
#[allow(clippy::too_many_arguments)]
fn cmd_index_lexical(
    vault: &Path,
    full: bool,
    rehash: bool,
    lang: &LangConfig,
    fold: bool,
    cfg: &Config,
    j: &mut Journal,
    stop: &Cancel,
) -> Result<IndexReport> {
    let t0 = Instant::now();
    let Walk { notes, files, exclude } = walk_notes(vault, Target::Lexical)?;
    report_empty(&notes, &files, "lexical", j);
    report_stranded(vault, &notes, "lexical", j);

    let dir = state_dir(vault);
    let old: Option<LexManifest> = (!full)
        .then(|| fs::read(lex_manifest_path(&dir)).ok())
        .flatten()
        .and_then(|b| serde_json::from_slice(&b).ok());

    let mut scan = scan_vault(
        &notes,
        &files,
        old.as_ref().map(|m| (&m.files, &m.stamps)),
        rehash,
        "lexical",
        j,
        stop,
    )?;

    // Chunk only what changed.  The languages of those notes may introduce a
    // field the schema does not have, and a schema change means the whole index
    // is rebuilt — so the language set is carried in the stored key and only
    // ever grows.
    //
    // Into a scratch journal, because this pass is discarded whole if the
    // analyzer turns out to have changed — and a note reported here and then
    // read again below would be reported twice.
    let mut chunks: Vec<Chunk> = Vec::new();
    let mut speculative = Journal::quiet();
    // Collected rather than reported, for the same reason: a rebuild chunks
    // these notes again and fails on them again.
    let mut failed: Vec<(String, String)> = Vec::new();
    for st in &scan.stale {
        stop.check()?;
        let f = notes.join(&st.path);
        match chunk_guarded(|| {
            chunk_file(
                &f,
                &st.path,
                &st.text,
                Some(&mut Lang { cfg: lang, journal: &mut speculative }),
                cfg,
                Target::Lexical,
                &LEXICAL_BUDGET,
            )
        }) {
            Ok(cs) => chunks.extend(cs),
            Err(why) => failed.push((st.path.clone(), why)),
        }
    }

    let previous = old.as_ref().and_then(|m| lexical::Analyzer::from_key(&m.key));
    let mut analyzer = lexical::Analyzer::widen(previous.as_ref(), &chunks, fold);
    let rebuilding = old.is_none() || previous.as_ref().map(|a| a.key()) != Some(analyzer.key());

    // A rebuild has to see every note, not only the changed ones — but the scan
    // above has already read most of them, and under `--full` it has read all of
    // them, since nothing was known to compare against.  Their text is still in
    // hand, so only the notes the scan skipped are opened here.
    if rebuilding {
        chunks.clear();
        failed.clear();
        let in_hand: std::collections::HashMap<&str, &str> =
            scan.stale.iter().map(|s| (s.path.as_str(), s.text.as_str())).collect();
        // Already known to be unopenable, and already recorded on `Scan`.
        // Trying again would fail again and say so a second time.
        let unopenable: std::collections::HashSet<&str> =
            scan.unreadable.iter().map(|(p, _)| p.as_str()).collect();
        let t_chunk = Instant::now();
        for (i, f) in files.iter().enumerate() {
            stop.check()?;
            j.progress(
                &Progress::new("lexical", "chunk", "files", i, t_chunk.elapsed().as_secs_f64())
                    .of(files.len()),
            );
            let path = rel_path(&notes, f);
            if unopenable.contains(path.as_str()) {
                continue;
            }
            // Only a note whose stamp matched reaches the disk here: the scan
            // never opened it, so nothing about it is known yet.
            let fresh;
            let text = match in_hand.get(path.as_str()) {
                Some(t) => *t,
                None => match fs::read_to_string(f) {
                    Ok(t) => {
                        fresh = t;
                        &fresh
                    }
                    Err(e) => {
                        j.remark(unreadable_note(&path, &e.to_string()));
                        continue;
                    }
                },
            };
            match chunk_guarded(|| {
                chunk_file(
                    f,
                    &path,
                    text,
                    Some(&mut Lang { cfg: lang, journal: j }),
                    cfg,
                    Target::Lexical,
                    &LEXICAL_BUDGET,
                )
            }) {
                Ok(cs) => chunks.extend(cs),
                Err(why) => failed.push((path, why)),
            }
        }
        j.progress(
            &Progress::new(
                "lexical",
                "chunk",
                "files",
                files.len(),
                t_chunk.elapsed().as_secs_f64(),
            )
            .of(files.len())
            .last(),
        );
        j.progress_done();
        // **The analyzer is decided again, now that every note has been read.**
        // Above it was widened over the *stale* chunks alone, which is right for
        // an incremental run and wrong for this one: a rebuild whose scan found
        // nothing stale widened over an empty list, so a vault whose stored key
        // could not be read at all came back with `langs=en` and stemmed its
        // German and Italian notes as English.  Nothing failed and nothing said
        // so; `lang:de` still answered, because the label is a stored field.
        //
        // Reachable exactly when `from_key` returns `None`, which is a version
        // bump -- so it bit on upgrade, on the vaults that most need stemming,
        // and only until some note changed.
        analyzer = lexical::Analyzer::widen(previous.as_ref(), &chunks, fold);
    } else {
        // Nothing was discarded, so the speculative pass is the real one.
        j.absorb(speculative);
    }
    // Once, whichever way the run went.  This used to sit inside the `else`,
    // because the rebuild opened every note again and would have named a broken
    // one a second time; it no longer opens what the scan already read.
    report_unreadable(&scan, j);
    forget_unparsable(&failed, &mut scan.hashes, &mut scan.stamps, j);
    // Every note chunked again loses its old passages, not only the ones that
    // came back with new chunks.  `lexical::sync` deletes by the path of a new
    // chunk, so a note edited down to nothing, or one the chunker failed on, kept
    // its old passages and a search still found them.  The semantic side
    // assembles its index from the new chunks and so never kept them.
    let gone: Vec<String> =
        scan.dropped.iter().cloned().chain(scan.stale.iter().map(|s| s.path.clone())).collect();

    if old.is_some() {
        writeln!(
            j.out,
            "{} org files · {} by stamp · {} restamped · {} changed · {} new · {} removed",
            files.len(),
            scan.by_stamp,
            scan.by_hash,
            scan.changed,
            scan.new,
            scan.dropped.len()
        )?;
    } else {
        writeln!(j.out, "{} org files", files.len())?;
    }

    let mut report = IndexReport {
        files: files.len(),
        chunks: chunks.len(),
        changed: scan.changed,
        new: scan.new,
        dropped: scan.dropped.len(),
        secs: t0.elapsed().as_secs_f64(),
        ..Default::default()
    };
    // A stamp that moved without its note changing is still news, and it is
    // this side's turn to record it: the semantic index has always refused the
    // early return for it, and this one returned before the manifest was
    // written — so a note that was `touch`ed, or restored by a sync, was re-read
    // and re-hashed by every lexical run from then on, which is precisely the
    // work a stamp exists to avoid.  The report said "1 restamped" each time.
    //
    // Written directly rather than by falling through to `lexical::sync`, which
    // would allocate a 50 MB writer and take an empty commit to index nothing.
    let restamped = old.as_ref().is_some_and(|m| m.stamps != scan.stamps);
    // And a change to the exclusion rules is news even when no note moved.
    // A rule that matches nothing changes no file, so every term above stays
    // empty and the run would return without recording the new rules -- after
    // which every search reports a stale list that no reindex can settle.
    // Found by driving it, not by a test: the run said it had nothing to do
    // and was right about the notes.
    let rerecorded = old.as_ref().is_some_and(|m| m.exclude != exclude);
    if !rebuilding && scan.stale.is_empty() && scan.dropped.is_empty() {
        if restamped || rerecorded {
            let why = if restamped { "the stamps" } else { "the exclusion list" };
            writeln!(j.out, "no chunks to write; refreshing {why}")?;
            save_lex_manifest(
                &dir,
                &LexManifest {
                    key: analyzer.key(),
                    config: cfg.hash_for(Target::Lexical),
                    exclude,
                    files: scan.hashes,
                    stamps: scan.stamps,
                },
            )?;
            // Not `unchanged`: the searchable index is exactly as it was, but
            // this run did write, and the semantic side says the same of the
            // same case.
            report.secs = t0.elapsed().as_secs_f64();
            return Ok(report);
        }
        writeln!(j.out, "nothing changed; lexical index left as it is")?;
        report.unchanged = true;
        return Ok(report);
    }
    if rebuilding && old.is_some() {
        // Stays on the report stream, where it has always been, *and* is
        // recorded: a client that asked for an incremental run and paid for a
        // full one is owed the reason.
        writeln!(j.out, "  analyzer changed ({}); rebuilding", analyzer.key())?;
        j.record(Remark::new(
            "index-rebuilt",
            format!("the analyzer changed ({}), so every note was re-indexed", analyzer.key()),
        ));
    }

    lexical::sync(&dir, &chunks, &gone, rebuilding, &analyzer)?;
    save_lex_manifest(
        &dir,
        &LexManifest {
            key: analyzer.key(),
            config: cfg.hash_for(Target::Lexical),
            exclude,
            files: scan.hashes,
            stamps: scan.stamps,
        },
    )?;
    writeln!(
        j.out,
        "lexical index: {} chunks written in {:.2}s",
        chunks.len(),
        t0.elapsed().as_secs_f64()
    )?;
    report.chunks = chunks.len();
    report.secs = t0.elapsed().as_secs_f64();
    Ok(report)
}

/// What an index run did, as data.
///
/// Returned rather than printed because `serve` shares this code and **stdout is
/// its JSON-RPC transport** — a stray `println!` here would splice prose into the
/// protocol and desynchronise the client.  The CLI renders this; the server
/// hands it back as the reply.
#[derive(Serialize, Default)]
struct IndexReport {
    files: usize,
    /// Chunks **written by this run**, which differs by index because they
    /// update differently: the semantic index rewrites `chunks.json` wholesale,
    /// so this is the whole index; the lexical one replaces only the notes that
    /// changed, so a run that merely drops a deleted note writes none.  Neither
    /// is "the size of the index" — ask `status` for that.
    chunks: usize,
    embedded: usize,
    /// Passages inside a *changed* note whose vector was reused because the
    /// passage itself did not change.  Distinct from the notes skipped whole:
    /// this is the saving on the files that really were edited.
    #[serde(skip_serializing_if = "is_zero")]
    carried: usize,
    /// Present only for the semantic index.
    #[serde(skip_serializing_if = "Option::is_none")]
    resplit: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bytes: Option<usize>,
    changed: usize,
    new: usize,
    dropped: usize,
    unchanged: bool,
    secs: f64,
}

/// How many chunks go to the model at once — and, because the model is locked for
/// exactly one of these, **how long a search waits during a rebuild**.
///
/// It was 64. Halving it halves the wait, exactly, and costs nothing measurable:
/// swept over 64/32/16/8 on 1,022 chunks of 20–400-word notes, p90 search latency
/// went 7.2 s → 3.7 s → 2.0 s → 0.9 s while throughput stayed at 10.4–12.1
/// chunks/s with the *ordering between batch sizes reshuffling run to run* — so
/// the differences are below a ~7% noise floor, not a trend. 16 takes 4× of the
/// available latency and keeps room above the size where per-call overhead would
/// start to tell on short notes, which is not a corpus this was measured on.
///
/// Throughput survives because `order` is sorted by token length: a smaller group
/// is still made of similar-length chunks, so fastembed's padding-to-longest
/// costs no more than it did. **Shrink this only while that sort is there.**
const BATCH: usize = 16;

/// What an index run yields: the numbers, and — when it wrote — the index it
/// wrote.
///
/// The second exists for the resident server, which used to re-read from disk
/// what this function had just held in memory.  A caller with nothing to adopt
/// drops it, which costs a move.
struct Indexed {
    report: IndexReport,
    /// `None` when the run changed nothing and so wrote nothing.  Present on
    /// every path that reached `save_index`, and on no other.
    built: Option<Built>,
}

// As for `cmd_index_lexical`: eight distinct inputs, none of which group.
#[allow(clippy::too_many_arguments)]
fn cmd_index(
    vault: &Path,
    full: bool,
    rehash: bool,
    m: &Model,
    cfg: &Config,
    j: &mut Journal,
    // The resident model to share.  `Some` for `serve` on a vault that something
    // has already searched.  `None` for the CLI, and for a vault that nothing has
    // searched: there is no model to share, so this loads one.  This never loads
    // a second model.  See the match below.
    lend: Option<&Mutex<TextEmbedding>>,
    stop: &Cancel,
) -> Result<Indexed> {
    let t0 = Instant::now();
    let Walk { notes, files, exclude } = walk_notes(vault, Target::Semantic)?;
    report_empty(&notes, &files, "semantic", j);
    report_stranded(vault, &notes, "semantic", j);

    let dir = semantic_dir(vault, m);
    let old = if full { None } else { load_index(&dir, m, j) };

    let scan = scan_vault(
        &notes,
        &files,
        old.as_ref().map(|ix| (&ix.files, &ix.stamps)),
        rehash,
        "semantic",
        j,
        stop,
    )?;
    report_unreadable(&scan, j);
    let Scan {
        mut hashes,
        mut stamps,
        reuse,
        stale,
        dropped,
        unreadable: _,
        by_stamp,
        by_hash,
        changed: changed_files,
        new: new_files,
    } = scan;
    let dropped = dropped.len();

    // Loaded only if something actually needs chunking.  A missing tokenizer is
    // the one warning that the *model* is about to be fetched — hundreds of
    // megabytes, before any of the work below starts — so it is said in advance
    // rather than explained afterwards.  fastembed offers no increments, only
    // the size, which is why this carries `bytes` and no `total`.
    let tok = if stale.is_empty() {
        None
    } else {
        let cold = find_tokenizer(m).is_err();
        if cold {
            let size = download_size(m);
            j.remark(Remark::new(
                "model-downloaded",
                fetching_now(m.name, size, " of weights, plus its tokenizer and config"),
            ));
            j.progress(&Progress::new("semantic", "download", "bytes", 0, 0.0).maybe_sized(size));
        }
        let t = tokenizer_for(m)?;
        if cold {
            j.progress_done();
        }
        Some(t)
    };

    // Assembled in file order with a slot per chunk.  Reused notes copy their
    // vectors straight across; stale ones leave zeroed slots that the embedding
    // pass fills, so chunks and vectors stay positionally aligned however much
    // of the corpus is carried over.
    let reused: std::collections::HashSet<&str> = reuse.iter().map(String::as_str).collect();
    let stale_text: std::collections::HashMap<&str, &str> =
        stale.iter().map(|s| (s.path.as_str(), s.text.as_str())).collect();
    let mut chunks: Vec<Chunk> = Vec::new();
    let mut vectors: Vec<f32> = Vec::new();
    let mut pending: Vec<usize> = Vec::new();
    let mut pending_len: Vec<usize> = Vec::new();
    let mut resplit = 0usize;

    // Every passage the old index holds, by what was embedded for it.
    //
    // The file-level fast path above skips notes that did not change at all;
    // this is the second chance for the notes that did.  A vector depends on
    // the heading path and the body and on nothing else in the chunk, so a note
    // edited in one place re-embeds that passage alone — which is what keeps a
    // `meetings.org` of three hundred meetings from costing three hundred
    // embeddings every time one line is added to it.  Line numbers shift for
    // everything below an insertion, but a line is metadata: the fresh chunk
    // keeps its new one and only the vector is carried over.
    //
    // Built from `chunks.json` and `vectors.f32` as they already are on disk,
    // so this costs no format change and no reindex to start working.
    let mut cached: std::collections::HashMap<u64, usize> = Default::default();
    if let Some(ix) = &old {
        for (i, c) in ix.chunks.iter().enumerate() {
            cached.entry(c.hash).or_insert(i);
        }
    }
    let mut carried = 0usize;
    let mut failed: Vec<(String, String)> = Vec::new();

    // From the policy and nowhere else, as on the lexical side — which is why
    // this is derived here rather than passed in: a second channel for it is a
    // second thing that can disagree with the hash in the manifest.  The
    // classifier it needs is loaded by the caller, before either index runs; a
    // caller that forgets leaves `accept_declared` reading a bad declaration as
    // "no such language" and saying nothing, which is the one silence this whole
    // path has.
    let lang = LangConfig { languages: cfg.languages.clone() };

    let t_chunk = Instant::now();
    for (i, f) in files.iter().enumerate() {
        stop.check()?;
        // Reported here, at the top, and never below: both branches under this
        // one leave the body early, so a counter at the bottom would skip every
        // note that did not change.  (Mind the `j` a few lines down — it is a
        // slot index shadowing the journal, which is why nothing may report
        // from inside that branch.)
        j.progress(
            &Progress::new("semantic", "chunk", "files", i, t_chunk.elapsed().as_secs_f64())
                .of(files.len()),
        );
        let path = rel_path(&notes, f);
        if reused.contains(path.as_str()) {
            if let Some(ix) = &old {
                for &j in ix.by_path.get(&path).map(Vec::as_slice).unwrap_or(&[]) {
                    chunks.push(ix.chunks[j].clone());
                    vectors.extend_from_slice(&ix.vectors[j * m.dim..(j + 1) * m.dim]);
                }
            }
            continue;
        }
        let Some(text) = stale_text.get(path.as_str()) else { continue };
        let tok = tok.as_ref().expect("tokenizer is loaded whenever anything is stale");
        let measure = |t: &str| n_tokens(tok, t);
        // One pass, in the model's own tokens.  Sections that had to be divided
        // are counted from the result — several chunks sharing a heading line —
        // rather than reported by the packer.
        let budget = Budget { measure: &measure, prefix: Some(m.passage) };
        let cs = match chunk_guarded(|| {
            chunk_file(
                f,
                &path,
                text,
                Some(&mut Lang { cfg: &lang, journal: j }),
                cfg,
                Target::Semantic,
                &budget,
            )
        }) {
            Ok(cs) => cs,
            Err(why) => {
                failed.push((path, why));
                continue;
            }
        };
        // A section that had to be divided shows up as consecutive chunks on one
        // heading line, so it is counted from the result rather than reported by
        // the packer — and counted once however many pieces it became.
        let (mut prev_line, mut counted) = (None, false);
        for c in cs {
            if prev_line == Some(c.heading_line) {
                if !counted {
                    resplit += 1;
                    counted = true;
                }
            } else {
                prev_line = Some(c.heading_line);
                counted = false;
            }
            // The hash *is* the identity now.  It used to be confirmed against
            // the strings, but the strings are no longer on disk — see the note
            // on `Chunk::hash` for what that costs.
            let hit = cached.get(&c.hash).copied();
            match hit {
                Some(j) => {
                    let ix = old.as_ref().expect("no cache without an old index");
                    vectors.extend_from_slice(&ix.vectors[j * m.dim..(j + 1) * m.dim]);
                    chunks.push(c);
                    carried += 1;
                }
                None => {
                    // Measured only for what will actually be embedded, which on
                    // an incremental run is a fraction of the corpus — the pass
                    // this replaced measured every chunk, reused ones included.
                    pending.push(chunks.len());
                    pending_len.push(measure(&format!("{}{}\n{}", m.passage, c.heading, c.text)));
                    chunks.push(c);
                    vectors.extend(std::iter::repeat_n(0.0, m.dim));
                }
            }
        }
    }
    j.progress(
        &Progress::new("semantic", "chunk", "files", files.len(), t_chunk.elapsed().as_secs_f64())
            .of(files.len())
            .last(),
    );
    j.progress_done();
    forget_unparsable(&failed, &mut hashes, &mut stamps, j);

    if old.is_some() {
        writeln!(
            j.out,
            "{} org files · {by_stamp} by stamp · {by_hash} restamped · \
             {changed_files} changed · {new_files} new · {dropped} removed",
            files.len()
        )?;
    } else {
        writeln!(j.out, "{} org files", files.len())?;
    }
    if resplit > 0 {
        // Printed, never recorded: `IndexReport.resplit` already carries this
        // number, so a remark would send the client the same fact twice.
        //
        // The budget that actually divided them, not the model's ceiling: those
        // were the same number when a single hardcoded limit did both jobs, and
        // this went on printing 512 after the budget became policy at 350.
        let _ = writeln!(
            j.warn,
            "  {resplit} sections were divided to fit the {}-token budget",
            cfg.chunk.of(Target::Semantic)
        );
    }
    // Rare enough to be worth naming when it happens: the heading was too long
    // to leave the passage room, so it was cut and the note is embedded under a
    // shortened path.  Silence here used to mean the body was truncated instead.
    //
    // One heading may hold several passages, so the pairs are deduped — by a set
    // rather than a scan, since this runs over every chunk of every incremental
    // run to produce three lines.
    let mut seen: Vec<(&str, usize)> = Vec::new();
    let mut once = std::collections::HashSet::new();
    for c in chunks.iter().filter(|c| c.embed_heading.is_some()) {
        let key = (c.path.as_str(), c.heading_line);
        if once.insert(key) {
            seen.push(key);
        }
    }
    if !seen.is_empty() {
        // The terminal wants a summary and three examples; a client wants the
        // list, so the two are produced separately rather than one from the
        // other.
        let _ = writeln!(
            j.warn,
            "  {} heading{} too long to leave the passage room, shortened for embedding:",
            seen.len(),
            if seen.len() == 1 { "" } else { "s" }
        );
        for (path, line) in seen.iter().take(3) {
            let _ = writeln!(j.warn, "    {path}:{line}");
        }
        for (path, line) in seen {
            j.record(
                Remark::new(
                    "heading-shortened",
                    "heading too long to leave the passage room; shortened for embedding".into(),
                )
                .at(path)
                .on_line(line),
            );
        }
    }
    // The carried count is what makes a large note cheap to edit, so it is
    // worth saying out loud rather than leaving as an unexplained small number
    // next to a file the user knows they changed.
    let reused_here =
        if carried > 0 { format!(" · {carried} unchanged within them") } else { String::new() };
    writeln!(
        j.out,
        "{} chunks · {} to embed{reused_here} · scanned in {:.2}s",
        chunks.len(),
        pending.len(),
        t0.elapsed().as_secs_f64()
    )?;
    let mut report = IndexReport {
        files: files.len(),
        chunks: chunks.len(),
        embedded: pending.len(),
        carried,
        resplit: Some(resplit),
        changed: changed_files,
        new: new_files,
        dropped,
        secs: t0.elapsed().as_secs_f64(),
        ..Default::default()
    };

    // Only a run that changes nothing at all may skip the write.  Dropping a
    // deleted note, or merely refreshing stamps, produces no work to embed but
    // must still be persisted.
    // `stale` rather than `pending`, now that a changed note can need no
    // embedding at all: its passages may all have been carried over, but its
    // line numbers moved and its hash is new, and both belong on disk.
    //
    // The question is whether the stamps *differ*, and it used to be asked as
    // `by_hash > 0` — "was anything confirmed by its hash".  Those come apart
    // under `--rehash`, which ignores every stamp and so hashes every note:
    // `by_hash` was then the file count on a vault where nothing had moved at
    // all, and each rehash rewrote the whole index — 10 MB on the reference
    // vault — to store stamps identical to the ones already there.  Comparing
    // the maps is exact, and a `BTreeMap` comparison of a few thousand keys
    // costs nothing beside what it saves.
    let restamped = old.as_ref().is_some_and(|ix| ix.stamps != stamps);
    // And a change to the exclusion rules is news even when no note moved.
    // A rule that matches nothing changes no file, so every term above stays
    // empty and the run would return without recording the new rules -- after
    // which every search reports a stale list that no reindex can settle.
    // Found by driving it, not by a test: the run said it had nothing to do
    // and was right about the notes.
    let rerecorded = old.as_ref().is_some_and(|ix| ix.exclude != exclude);
    if pending.is_empty()
        && stale.is_empty()
        && dropped == 0
        && !restamped
        && !rerecorded
        && old.is_some()
    {
        writeln!(j.out, "nothing changed; index left as it is")?;
        report.unchanged = true;
        // Nothing was written, so there is nothing to adopt: a server keeps the
        // version it is already serving rather than reloading an identical one.
        return Ok(Indexed { report, built: None });
    }

    if pending.is_empty() {
        writeln!(j.out, "no new text to embed; rewriting the manifest")?;
    } else {
        // Share the caller's model, or load one if there is none to share.  This
        // never loads a second model.  It did so above a chunk-count threshold,
        // to keep the resident model for searches alone.  That gave a p90 of
        // 41 ms instead of 1.7 s for a query during a rebuild.  It cost 229 MB on
        // the smallest model, and it kept that memory until the process exited.
        // See CLAUDE.md for why the trade was refused.
        //
        // The model is behind a `Mutex` in both cases, so there is one path and
        // not two.  An uncontended lock costs ~20 ns against a batch of seconds.
        // A contended one is the point of the loop below.
        let t1 = Instant::now();
        let owned;
        let model: &Mutex<TextEmbedding> = match lend {
            Some(resident) => resident,
            None => {
                owned = Mutex::new(model_with(m.which.clone(), None, false)?);
                writeln!(j.out, "model loaded in {:.2}s", t1.elapsed().as_secs_f64())?;
                &owned
            }
        };

        let t2 = Instant::now();
        // Heading path prepended so a passage carries the context it sits under.
        let texts: Vec<String> = pending.iter().map(|&i| embedded_as(m, &chunks[i])).collect();
        let total_tokens: usize = pending_len.iter().sum();

        // Sorted by tokens, not characters.  fastembed pads each batch to its
        // longest member, and chars-per-token runs from about 2.0 in the
        // LaTeX-heavy notes to 4.0 in prose, so a character sort leaves batches
        // uneven in the dimension that actually costs.  The lengths come from
        // the pass that enforced the token limit, so nothing is tokenized twice.
        let mut order: Vec<usize> = (0..texts.len()).collect();
        order.sort_unstable_by_key(|&i| pending_len[i]);

        // The sort groups each batch by length.  The batches then run in a
        // shuffled order.  These are two separate things: the grouping removes
        // the padding, and it survives the shuffle, because a batch keeps its
        // members whichever position it runs in.
        //
        // Sorted order ran every short batch first and every long batch last, so
        // the chunks per second on the progress line fell for the whole run and
        // the eta fell with it.  Measured on 713 chunks: the cumulative rate went
        // from 109.9/s at one tenth of the work to 28.4/s at the end, a drift of
        // 3.9 times.  Shuffled, the same run went from 41.1/s to 27.8/s, a drift
        // of 1.5.  A run that reports itself slowing down looks like a run in
        // trouble.
        //
        // This costs no throughput: 25.1 s sorted against 25.7 s shuffled, and
        // the order of those two changes between runs.  It also changes no
        // vector.  fastembed embeds a batch from its own members and pads to the
        // longest of them, so the output does not depend on when the batch runs.
        // `the_batch_order_does_not_change_the_vectors` holds that, by indexing
        // one vault under two seeds and comparing the two files.
        //
        // The write-back below is what that test really guards.  A vector goes to
        // `pending[i]`, the chunk's own slot, so the file does not depend on the
        // order.  Write sequentially instead and a shuffled run scrambles every
        // vector against its chunk, which no length check can see.
        let batches: Vec<&[usize]> = order.chunks(BATCH).collect();

        let (mut done, mut tokens_done) = (0usize, 0usize);
        for group in batch_order(batches.len(), shuffle_seed()).into_iter().map(|b| batches[b]) {
            stop.check()?;
            let batch: Vec<&str> = group.iter().map(|&i| texts[i].as_str()).collect();
            // Locked for one batch and released between them, which is what
            // lets a query embed itself while a rebuild is running.  Held over
            // the embed alone: the copying and reporting below need the results,
            // not the model.
            let vs = {
                let mut model = lock(model);
                model.embed(&batch, Some(BATCH)).map_err(|e| anyhow!("embedding: {e}"))?
            };
            // `std::sync::Mutex` promises no fairness, and a thread that unlocks
            // and immediately relocks tends to beat one that has been waiting —
            // so a query could sit through several batches.  The bookkeeping
            // below is the window; this makes the hand-off likely rather than
            // lucky.
            std::thread::yield_now();
            for (&i, mut v) in group.iter().zip(vs) {
                normalize(&mut v);
                let slot = pending[i] * m.dim;
                vectors[slot..slot + m.dim].copy_from_slice(&v);
            }
            done += group.len();
            tokens_done += group.iter().map(|&i| pending_len[i]).sum::<usize>();
            let el = t2.elapsed().as_secs_f64();
            // Tokens per second is near flat once padding is gone, so remaining
            // work divided by it is an estimate rather than an extrapolation.
            // One report per completed batch — the unit the work is actually
            // done in, ~1.8 s apart on a large vault.  Nothing here decides how
            // often that is drawn or sent; the terminal takes every one.
            let p = Progress::new("semantic", "embed", "chunks", done, el)
                .of(texts.len())
                .tokens(tokens_done, total_tokens);
            j.progress(&if done == texts.len() { p.last() } else { p });
        }
        j.progress_done();
        writeln!(
            j.out,
            "embedded {} chunks in {:.1}s ({:.0}/s)",
            texts.len(),
            t2.elapsed().as_secs_f64(),
            texts.len() as f64 / t2.elapsed().as_secs_f64()
        )?;
    }

    let written = save_index(&dir, m, cfg, exclude, &chunks, &vectors, hashes, stamps)?;
    writeln!(
        j.out,
        "wrote {} ({:.1} MB of vectors) in {:.2}s total",
        dir.display(),
        written as f64 / 1e6,
        t0.elapsed().as_secs_f64()
    )?;
    report.bytes = Some(written);
    report.secs = t0.elapsed().as_secs_f64();
    // Committed to disk and handed over in one piece.  What is returned is
    // exactly what was written — `save_index` serialised these very vectors —
    // which is what makes adopting it as legitimate as reading it back.
    Ok(Indexed { report, built: Some(Built { chunks, vectors, exclude }) })
}

/// Print hits grouped by note.
///
/// A note that matches a query tends to match it in several places, and a flat
/// top-k then spends every slot on one document.  Each note appears once, at
/// the rank of its best chunk, with its other matching sections beneath it.
/// The corpus's own noise floor under one model: the mean and spread of the
/// cosine between chunks that have nothing to do with each other.
///
/// Reported alongside the raw score because a raw cosine means nothing on its
/// own — these embeddings are strongly anisotropic, so *every* pair scores high.
/// Measured on a 951-note vault: unrelated chunks average 0.563 under
/// `bge-small-en` and 0.801 under `e5-small`, and the mean vector of the whole
/// corpus keeps 75% and 90% of unit length respectively.  Expressed in units of
/// this floor the two models agree — a top hit is ~2.2σ under either — where
/// their raw scores (0.755 and 0.883) share no scale at all.
///
/// Derived from the vectors and never stored: it costs a few milliseconds to
/// recompute, it cannot go stale that way, and storing it would mean a format
/// bump and a full re-embed for a number that is only ever displayed.
/// xorshift64, seeded from a constant.
///
/// Deterministic on purpose.  Both callers must give the same answer on every
/// run: `Baseline` so an index reports the same z-scores, and the embed loop so
/// two runs over one vault do the same work in the same order.  Do not seed this
/// from the clock.
struct Rng(u64);

/// The seed both callers start from.  Named so a test can pass a different one
/// to `batch_order` and get a different permutation of the same batches.
const SEED: u64 = 0x2545_F491_4F6C_DD1D;

impl Rng {
    fn new() -> Rng {
        Rng::from_seed(SEED)
    }

    /// Any odd seed will do; xorshift64 only fails on zero.
    fn from_seed(seed: u64) -> Rng {
        Rng(if seed == 0 { SEED } else { seed })
    }

    fn next(&mut self) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 33) as usize
    }
}

/// The positions of N batches, shuffled.
///
/// Its own function so a test can compare two seeds.  See
/// `the_batch_order_does_not_change_the_vectors`, which is the only reason
/// `cmd_index` reads the seed through `shuffle_seed` instead of using `SEED`.
fn batch_order(n: usize, seed: u64) -> Vec<usize> {
    let mut at: Vec<usize> = (0..n).collect();
    let mut rng = Rng::from_seed(seed);
    for i in (1..n).rev() {
        at.swap(i, rng.next() % (i + 1));
    }
    at
}

/// `SEED`, except under test.
///
/// The seam exists for one test, and it is `#[cfg(test)]` so the shipped binary
/// keeps a constant and cannot be talked into a different order by anything.
/// A thread-local rather than a global, because the tests run on threads and a
/// global would race the way `std::env::set_var` does.
#[cfg(not(test))]
fn shuffle_seed() -> u64 {
    SEED
}

// A note whose chunking panics, so a test can reach the path that skips it.
// No real input panics once a bug is fixed, and the path must outlive the fix.
#[cfg(test)]
thread_local! {
    static PLANTED_PANIC: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
thread_local! {
    static SEED_OVERRIDE: std::cell::Cell<u64> = const { std::cell::Cell::new(SEED) };
}

#[cfg(test)]
fn shuffle_seed() -> u64 {
    SEED_OVERRIDE.with(std::cell::Cell::get)
}

#[derive(Clone, Copy)]
struct Baseline {
    mean: f32,
    sd: f32,
}

impl Baseline {
    /// Sampled rather than exhaustive: 20k pairs settle the mean to ~3 decimal
    /// places and all-pairs would be 18M dot products.  Deterministically
    /// seeded, so the same index always reports the same figure.
    fn of(vectors: &[f32], dim: usize) -> Option<Baseline> {
        let n = vectors.len() / dim;
        if n < 3 {
            return None;
        }
        let mut rng = Rng::new();
        let samples = 20_000.min(n * n);
        let mut cs: Vec<f32> = Vec::with_capacity(samples);
        for _ in 0..samples {
            let (a, b) = (rng.next() % n, rng.next() % n);
            if a == b {
                continue;
            }
            let (x, y) = (&vectors[a * dim..(a + 1) * dim], &vectors[b * dim..(b + 1) * dim]);
            cs.push(x.iter().zip(y).map(|(p, q)| p * q).sum::<f32>());
        }
        if cs.len() < 2 {
            return None;
        }
        let mean = cs.iter().sum::<f32>() / cs.len() as f32;
        let var = cs.iter().map(|c| (c - mean) * (c - mean)).sum::<f32>() / cs.len() as f32;
        Some(Baseline { mean, sd: var.sqrt().max(f32::EPSILON) })
    }

    fn z(&self, score: f32) -> f32 {
        (score - self.mean) / self.sd
    }
}

/// One outline node's passages, at the rank of its best one.
struct Group<'a> {
    /// Vault-relative path of the note the node lives in.
    path: String,
    /// Outline path of the node, e.g. `Meetings > Meeting 021 > Decisions`.
    heading: String,
    hits: Vec<(f32, &'a Chunk)>,
}

/// The hits to show, grouped by outline node and capped by `LIM`.
///
/// Grouped by node rather than by file because the file stops being the note
/// the moment someone keeps three hundred meetings in one: every hit would
/// carry the same headline, and the id printed with it would belong to
/// whichever passage happened to rank highest.  A node is the note in both
/// vault shapes — with one note per file it *is* the file.
///
/// The caps are counted per file even so, because that is where crowding
/// happens: without it a single note with fifty matching sections would fill
/// the list before the second note was reached.
///
/// Shared by the human report and the JSON output so the two can never disagree
/// about what was found — only about how it is written down.
fn select<'a>(scored: &[(f32, &'a Chunk)], lim: Limits) -> Vec<Group<'a>> {
    let mut groups: Vec<Group<'a>> = Vec::new();
    // Passages already taken from each file, in the order the files were first
    // reached, so `lim.files` counts notes and not nodes.
    let mut taken: Vec<(String, usize)> = Vec::new();
    for (score, c) in scored {
        let i = match taken.iter().position(|(p, _)| *p == c.path) {
            Some(i) => i,
            None => {
                if taken.len() == lim.files {
                    continue;
                }
                taken.push((c.path.clone(), 0));
                taken.len() - 1
            }
        };
        if taken[i].1 == lim.per_file {
            continue;
        }
        taken[i].1 += 1;
        match groups.iter_mut().find(|g| g.path == c.path && g.heading == c.heading) {
            Some(g) => g.hits.push((*score, c)),
            None => groups.push(Group {
                path: c.path.clone(),
                heading: c.heading.clone(),
                hits: vec![(*score, c)],
            }),
        }
    }
    groups
}

/// A section's passages, as the caller wants to see them: each on its own, or
/// the section once.
///
/// Off by default, because the index now knows where each passage *is* — a
/// divided section's pieces have their own spans, so they can be jumped to
/// individually and there is no reason to hide the one that actually matched
/// behind the top of its section. On, a section appears once, scored by its
/// best passage and spanning all of them, which suits a list where one line per
/// place is the point.
fn merged<'a>(g: &Group<'a>, merge: bool) -> Vec<(f32, &'a Chunk, (usize, usize))> {
    if !merge {
        return g.hits.iter().map(|(s, c)| (*s, *c, (c.start_line, c.end_line))).collect();
    }
    let (best, c) = g.hits[0];
    let start = g.hits.iter().map(|(_, c)| c.start_line).min().unwrap_or(c.start_line);
    let end = g.hits.iter().map(|(_, c)| c.end_line).max().unwrap_or(c.end_line);
    vec![(best, c, (start, end))]
}

/// Notes opened while rendering one result list, so a file holding several hits
/// is read once.
type Notes = std::collections::HashMap<String, Option<Vec<String>>>;

/// Read a passage back out of the note it came from.
///
/// The index records *where* a passage was, not what it said, so this is where a
/// result gets its text — and what comes back is the real document. The code a
/// `[src bash]` placeholder stands for is in the file, so it appears here even
/// though it never reached the index.
///
/// A file that has moved or shrunk since indexing yields nothing rather than an
/// error or the wrong lines: an index a little behind its vault should still
/// answer, visibly missing a preview rather than inventing one.
fn passage(root: &Path, path: &str, span: (usize, usize), notes: &mut Notes) -> String {
    let (start, end) = span;
    let lines = notes.entry(path.to_string()).or_insert_with(|| {
        fs::read_to_string(root.join(path)).ok().map(|s| s.lines().map(str::to_string).collect())
    });
    let Some(lines) = lines else { return String::new() };
    if start == 0 || start > end || end > lines.len() {
        return String::new();
    }
    lines[start - 1..end].join("\n")
}

/// Everything an editor needs to show a hit and jump to it, without parsing
/// anything: an absolute path so it need not know where the vault is, the
/// `:ID:` when there is one so it can jump through `org-id` and survive the note
/// moving, and the line as the fallback when there is not.
fn hits_json(
    root: &Path,
    scored: &[(f32, &Chunk)],
    lim: Limits,
    merge: bool,
    base: Option<Baseline>,
) -> serde_json::Value {
    let mut notes = Notes::new();
    let hits: Vec<serde_json::Value> = select(scored, lim)
        .iter()
        .flat_map(|g| merged(g, merge))
        .map(|(score, c, span)| {
            let (title, section) = match c.heading.split_once(" > ") {
                Some((t, rest)) => (t, Some(rest)),
                None => (c.heading.as_str(), None),
            };
            serde_json::json!({
                "score": score,
                // How far above the corpus's own noise floor, in its standard
                // deviations.  Comparable across models and queries where the
                // raw score is not.  Null for lexical hits: BM25 is unbounded
                // and has no such floor.
                "z": base.map(|b| b.z(score)),
                "path": c.path,
                "file": root.join(&c.path),
                // The heading's line, which is what a client jumps to.  Named
                // for what it is: plain `line` read as "the line of the hit",
                // which it never was.
                "headingLine": c.heading_line,
                // The lines this passage was built from, so a client can read
                // or highlight the region itself rather than trusting `text`.
                "startLine": span.0,
                "endLine": span.1,
                "id": c.id,
                "title": title,
                "section": section,
                "heading": c.heading,
                "tags": c.tags,
                "todo": c.todo,
                "priority": c.priority.map(|p| p.to_string()),
                // Null rather than "" on semantic hits, which carry no language.
                "lang": (!c.lang.is_empty()).then_some(&c.lang),
                // Read from the note, not from the index: the real passage,
                // code blocks and all.
                "text": passage(root, &c.path, span, &mut notes),
            })
        })
        .collect();
    serde_json::json!({ "hits": hits })
}

/// Print the hits.
///
/// With a BASELINE each score is annotated with how many standard deviations it
/// sits above the corpus's own noise floor.  The raw cosine alone is mostly a
/// constant offset that differs by model — unrelated chunks already score 0.56
/// under BGE and 0.80 under E5 — so it cannot be read without that context.
/// BM25 has no such floor, so lexical hits pass `None` and show their score
/// alone.
fn report(
    root: &Path,
    scored: &[(f32, &Chunk)],
    lim: Limits,
    merge: bool,
    baseline: Option<&Baseline>,
) {
    let groups = select(scored, lim);
    let mut notes = Notes::new();
    // The headline figure, where notes are compared with each other.
    let rank = |s: f32| match baseline {
        Some(b) => format!("{s:.3} ({:+.1}σ)", b.z(s)),
        None => format!("{s:.3}"),
    };

    for g in &groups {
        let (best, c) = g.hits[0];
        // The whole outline path, which begins with the note's title: it reads
        // as the title itself for a note that has no headings, and locates the
        // hit inside a file that holds hundreds of them.
        println!("\n{}  {}", rank(best), g.heading);
        println!("       {}:{}", g.path, c.heading_line);
        // The node's own id, now that a group is a node: it jumps to the
        // passage rather than to whatever the file happens to start with.
        if let Some(id) = &c.id {
            println!("       id:{id}");
        }
        if !c.tags.is_empty() || c.todo.is_some() {
            let todo = c.todo.as_deref().map(|t| format!("{t} ")).unwrap_or_default();
            let tags =
                if c.tags.is_empty() { String::new() } else { format!(":{}:", c.tags.join(":")) };
            println!("       {todo}{tags}");
        }
        let shown = merged(g, merge);
        for (score, c, span) in &shown {
            let preview: String = passage(root, &c.path, *span, &mut notes)
                .split_whitespace()
                .take(20)
                .collect::<Vec<_>>()
                .join(" ");
            // Several passages here means one section outran the budget and was
            // divided; each is labelled with the lines it covers, since they
            // share a heading and only the span tells them apart.  Raw score:
            // within one node every passage shares the same offset, so the
            // comparison that matters is between them.
            if shown.len() > 1 {
                println!("       · {score:.3} L{}–{}", span.0, span.1);
                println!("               {preview}…");
            } else {
                println!("       {preview}…");
            }
        }
    }
}

fn describe_filters(f: &Filters) -> String {
    let mut parts = Vec::new();
    for t in &f.tags {
        parts.push(format!("tag:{t}"));
    }
    for t in &f.not_tags {
        parts.push(format!("-tag:{t}"));
    }
    for d in &f.dirs {
        parts.push(format!("dir:{d}"));
    }
    for d in &f.not_dirs {
        parts.push(format!("-dir:{d}"));
    }
    for t in &f.todos {
        parts.push(format!("todo:{t}"));
    }
    for t in &f.not_todos {
        parts.push(format!("-todo:{t}"));
    }
    for l in &f.langs {
        parts.push(format!("lang:{l}"));
    }
    for l in &f.not_langs {
        parts.push(format!("-lang:{l}"));
    }
    parts.join(" ")
}

/// Pick which model's index to search.
///
/// `--model` selects an index here rather than overriding one: the query must be
/// embedded by whatever embedded the corpus, so it can only name an index that
/// exists, never impose a model on vectors built by another.
fn choose_index(vault: &Path, want: Option<&'static Model>) -> Result<&'static Model> {
    let built = built_models(vault);
    let names: Vec<&str> = built.iter().map(|m| m.name).collect();
    // Spelled without flags: `index` is a CLI subcommand and a `serve` method
    // both, but `--model` exists only on one of them, and telling an editor's
    // user to pass a flag is telling them to go somewhere they are not.
    let missing = |m: Option<&Model>| {
        let for_model = m.map(|m| format!(" for {}", m.name)).unwrap_or_default();
        fault(
            "no-index",
            serde_json::json!({ "target": "semantic", "model": m.map(|m| m.name),
                                "built": &names, "remedy": "index" }),
            match names.as_slice() {
                [] => format!("no semantic index{for_model} — build one first"),
                _ => format!("no semantic index{for_model}; built: {}", names.join(", ")),
            },
        )
    };
    match want {
        Some(m) if built.iter().any(|b| b.name == m.name) => Ok(m),
        Some(m) => Err(missing(Some(m))),
        None => match built.as_slice() {
            [] => Err(missing(None)),
            [only] => Ok(only),
            // Several to choose from: prefer the default, else make it explicit
            // rather than picking for them.
            many => many.iter().find(|m| m.name == DEFAULT_MODEL).copied().ok_or_else(|| {
                fault(
                    "ambiguous-model",
                    serde_json::json!({ "built": &names }),
                    format!("several indexes ({}); name which one", names.join(", ")),
                )
            }),
        },
    }
}

/// Say when the index answering was built under different exclusion rules.
///
/// The search still answers, because every hit it returns is a real hit. Only
/// the set of notes the index covers has moved, so this is a warning and never
/// a failure. The remedy is a plain incremental run and never `--full`: a rule
/// added costs no embedding at all, and one removed costs only the notes that
/// come back.
///
/// STORED is `None` when there is no manifest to read, and then there is no
/// index either. That is reported by the search itself, in its own words.
///
/// A file that will not parse says nothing here. It already fails the `index`
/// this message would send the reader to, and saying so twice helps nobody.
fn warn_stale_excludes(vault: &Path, notes: &Path, target: Target, stored: Option<u64>) {
    let Some(stored) = stored else { return };
    let Ok(current) = Excludes::read(vault, notes) else { return };
    if current.hash(target) == stored {
        return;
    }
    eprintln!(
        "this index was built with a different exclusion list, so these results follow \
         the old list\nrun `org-semantic index {}` to update it",
        vault.display()
    );
}

fn cmd_search(
    vault: &Path,
    query: &str,
    lim: Limits,
    merge: bool,
    want: Option<&'static Model>,
    json: bool,
) -> Result<()> {
    let m = choose_index(vault, want)?;
    let ix = Index::read(&semantic_dir(vault, m), m)?;
    let n = ix.chunks.len();
    // Where the notes are, which is what a passage is read back from and what a
    // `dir:` predicate is relative to -- a chunk's path is relative to that
    // root, not to the directory the index sits in.
    let notes = notes_root(vault)?;
    warn_stale_excludes(
        vault,
        &notes,
        Target::Semantic,
        stored_hash::<StoredExcludes>(&semantic_dir(vault, m).join("manifest.json"))
            .map(|m| m.exclude),
    );

    // Predicates constrain which chunks are considered; only the remaining free
    // text is embedded.
    let mut f = parse_query(query);
    f.relative_to(&notes)?;
    let candidates: Vec<usize> = (0..n).filter(|&i| f.matches(&ix.chunks[i])).collect();
    if !f.is_empty() && !json {
        println!("filter: {} → {} of {n} chunks", describe_filters(&f), candidates.len());
    }
    if candidates.is_empty() {
        // No match is an answer, not an error: a caller reading JSON gets an
        // empty list rather than prose it would have to recognise.
        if json {
            println!("{}", hits_json(&notes, &[], lim, merge, None));
        } else {
            println!("no chunk matches those filters");
        }
        return Ok(());
    }
    if f.text.trim().is_empty() {
        return Err(anyhow!("nothing to search for: the query is only filters"));
    }

    let t0 = Instant::now();
    let mut model = model_with(m.which.clone(), None, false)?;
    let load = t0.elapsed();

    let t1 = Instant::now();
    let mut q = model
        .embed(&[format!("{}{}", m.query, f.text)], None)
        .map_err(|e| anyhow!("embedding query: {e}"))?
        .remove(0);
    normalize(&mut q);
    let embed = t1.elapsed();

    let t2 = Instant::now();
    let mut scored: Vec<(f32, usize)> = candidates
        .iter()
        .map(|&i| {
            let s = &ix.vectors[i * m.dim..(i + 1) * m.dim];
            (s.iter().zip(&q).map(|(a, b)| a * b).sum::<f32>(), i)
        })
        .collect();
    scored.sort_unstable_by(|a, b| b.0.total_cmp(&a.0));
    let search = t2.elapsed();

    let hits: Vec<(f32, &Chunk)> = scored.iter().map(|(s, i)| (*s, &ix.chunks[*i])).collect();
    if json {
        println!("{}", hits_json(&notes, &hits, lim, merge, ix.baseline));
        return Ok(());
    }
    report(&notes, &hits, lim, merge, ix.baseline.as_ref());
    eprintln!(
        "\n[model load {:.0}ms · query embed {:.0}ms · search over {} vectors {:.2}ms]",
        load.as_secs_f64() * 1000.0,
        embed.as_secs_f64() * 1000.0,
        candidates.len(),
        search.as_secs_f64() * 1000.0
    );
    Ok(())
}

/// Time embedding on a slice of the vault, to get a rate before committing to a
/// full run.  Reports the chunk-length distribution too, since throughput on
/// this workload is set by tokens rather than by chunk count.
fn cmd_bench(vault: &Path, n: usize, which_config: &str) -> Result<()> {
    let Walk { notes, files, .. } = walk_notes(vault, Target::Semantic)?;
    // Packed with the real tokenizer, or this measures chunks the indexer would
    // never produce.
    let m = model_named(DEFAULT_MODEL)?;
    let tok = tokenizer_for(m)?;
    let measure = |t: &str| n_tokens(&tok, t);
    let budget = Budget { measure: &measure, prefix: Some(m.passage) };
    let mut chunks = Vec::new();
    for f in &files {
        if let Ok(text) = fs::read_to_string(f) {
            chunks.extend(chunk_file(
                f,
                &rel_path(&notes, f),
                &text,
                None,
                &Config::default(),
                Target::Semantic,
                &budget,
            ));
        }
        if chunks.len() >= n {
            break;
        }
    }
    chunks.truncate(n);

    let mut lens: Vec<usize> = chunks.iter().map(|c| c.heading.len() + c.text.len()).collect();
    lens.sort_unstable();
    let total: usize = lens.iter().sum();
    println!(
        "{} chunks · chars: mean {} · median {} · p90 {} · max {}",
        lens.len(),
        total / lens.len().max(1),
        lens[lens.len() / 2],
        lens[lens.len() * 9 / 10],
        lens[lens.len() - 1]
    );

    let texts: Vec<String> = chunks.iter().map(|c| embedded_as(m, c)).collect();

    // One configuration per process: an ORT session that is merely dropped does
    // not necessarily return its arena, and running four in a row was enough to
    // get the process OOM-killed.
    let configs: Vec<(&str, EmbeddingModel, Option<usize>, bool)> = match which_config {
        "cpu512" => vec![("CPU  f32 max_len 512", EmbeddingModel::BGESmallENV15, Some(512), false)],
        "cpu256" => vec![("CPU  f32 max_len 256", EmbeddingModel::BGESmallENV15, Some(256), false)],
        "coreml512" => {
            vec![("CoreML f32 max_len 512", EmbeddingModel::BGESmallENV15, Some(512), true)]
        }
        "coreml256" => {
            vec![("CoreML f32 max_len 256", EmbeddingModel::BGESmallENV15, Some(256), true)]
        }
        other => return Err(anyhow!("unknown config {other}")),
    };
    for (label, which, max_len, coreml) in configs {
        let t0 = Instant::now();
        let mut m = match model_with(which, max_len, coreml) {
            Ok(m) => m,
            Err(e) => {
                println!("  {label}: unavailable ({e})");
                continue;
            }
        };
        let load = t0.elapsed();
        let t1 = Instant::now();
        match m.embed(&texts, Some(64)) {
            Ok(v) => {
                let el = t1.elapsed().as_secs_f64();
                println!(
                    "  {label}: load {:.2}s · {} chunks in {:.1}s = {:.0}/s",
                    load.as_secs_f64(),
                    v.len(),
                    el,
                    v.len() as f64 / el
                );
            }
            Err(e) => println!("  {label}: failed ({e})"),
        }
    }
    Ok(())
}

/// Report the token-length distribution of every chunk, and how many would be
/// silently truncated.  fastembed sets `TruncationParams { max_length }` on the
/// tokenizer, so a chunk over the limit loses its tail with no error — and
/// characters are a poor proxy for tokens in notes full of LaTeX and German.
fn cmd_tokens(vault: &Path, limit: usize, m: &Model) -> Result<()> {
    let tok = tokenizer_for(m)?;

    let Walk { notes, files, .. } = walk_notes(vault, Target::Semantic)?;
    // The same packing the index applies — one pass, in tokens — so this reports
    // what is actually embedded rather than the raw sections.
    let measure = |s: &str| n_tokens(&tok, s);
    let budget = Budget { measure: &measure, prefix: Some(m.passage) };
    let mut chunks = Vec::new();
    for f in &files {
        if let Ok(text) = fs::read_to_string(f) {
            chunks.extend(chunk_file(
                f,
                &rel_path(&notes, f),
                &text,
                None,
                &Config::default(),
                Target::Semantic,
                &budget,
            ));
        }
    }
    println!("{} chunks packed to the policy's budget", chunks.len());
    let texts: Vec<String> = chunks.iter().map(|c| embedded_as(m, c)).collect();

    let mut lens: Vec<(usize, usize)> = Vec::with_capacity(texts.len());
    for (i, t) in texts.iter().enumerate() {
        let len = encoded_len(&tok, t).map_err(|e| anyhow!("tokenizing: {e}"))?;
        lens.push((len, i));
    }
    let mut sorted: Vec<usize> = lens.iter().map(|(n, _)| *n).collect();
    sorted.sort_unstable();
    let n = sorted.len();
    let over: Vec<&(usize, usize)> = lens.iter().filter(|(t, _)| *t > limit).collect();
    let lost: usize = over.iter().map(|(t, _)| t - limit).sum();
    let total: usize = sorted.iter().sum();

    println!(
        "{n} chunks · tokens: median {} · p90 {} · p99 {} · max {}",
        sorted[n / 2],
        sorted[n * 9 / 10],
        sorted[n * 99 / 100],
        sorted[n - 1]
    );
    println!("total {total} tokens · {} chunks over {limit} ({:.1}%) · {lost} tokens truncated ({:.2}% of corpus)",
             over.len(), 100.0 * over.len() as f64 / n as f64,
             100.0 * lost as f64 / total as f64);
    println!(
        "chars-per-token overall: {:.2}",
        texts.iter().map(|t| t.len()).sum::<usize>() as f64 / total as f64
    );
    for (t, i) in over.iter().take(8) {
        println!("  {t} tokens · {} chars · {}", texts[*i].len(), chunks[*i].heading);
    }
    Ok(())
}

/// How many bytes a HEAD says are behind URL, if it says.
fn head_size(url: &str) -> Option<u64> {
    let resp = ureq::head(url).call().ok()?;
    resp.headers().get("content-length")?.to_str().ok()?.parse().ok()
}

/// What a first run has to fetch, asked of the place it will be fetched from.
///
/// Nothing here is guessed and nothing is kept in step by hand.  fastembed
/// publishes the repo, the file it takes and any sidecar it needs
/// (`ModelInfo::model_code` / `model_file` / `additional_files`), so following
/// that metadata follows fastembed's own choices — including the ones that make
/// a curated number wrong.  `multilingual-e5-large` is both traps at once: it
/// comes from `Qdrant/multilingual-e5-large-onnx` rather than the `intfloat`
/// repo anyone would guess, and its weights are a 2.2 GB `model.onnx_data`
/// beside a 546 kB `model.onnx`.
///
/// `HF_ENDPOINT` is honoured because fastembed honours it, or a mirrored install
/// would be quoted the size of a file it is not going to fetch.
///
/// `None` when the answer cannot be had, and never an error: the announcement
/// then says a download is happening without saying how large, and an index is
/// not going to fail because a HEAD did not come back.
fn download_size(m: &Model) -> Option<u64> {
    let info = TextEmbedding::list_supported_models().into_iter().find(|i| i.model == m.which)?;
    let endpoint =
        std::env::var("HF_ENDPOINT").unwrap_or_else(|_| "https://huggingface.co".to_string());
    let mut total = 0;
    for f in std::iter::once(&info.model_file).chain(info.additional_files.iter()) {
        total += head_size(&format!("{endpoint}/{}/resolve/main/{f}", info.model_code))?;
    }
    Some(total)
}

/// Where fastembed caches a model's files.
fn model_cache_root(m: &Model) -> Result<PathBuf> {
    let code = TextEmbedding::list_supported_models()
        .into_iter()
        .find(|i| i.model == m.which)
        .map(|i| i.model_code)
        .ok_or_else(|| anyhow!("fastembed does not know {}", m.name))?;
    Ok(cache_dir().join(format!("models--{}", code.replace('/', "--"))))
}

/// Bytes of `.onnx*` files under DIR, at any depth.
///
/// **Recursive, because the weights are not where a first guess puts them:**
/// hf-hub lays them out as `snapshots/<rev>/onnx/model.onnx`, a level below the
/// snapshot, and a flat scan reported `null` for a model that was plainly cached.
/// Its own function so that can be tested without a model in the cache — the
/// `#[ignore]`d integration test would let exactly that regression through on a
/// machine with an empty cache.
///
/// `metadata` rather than `symlink_metadata`: it follows the link hf-hub threads
/// to `blobs/`, which is where the bytes actually are.
fn onnx_bytes(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else { return 0 };
    entries
        .flatten()
        .map(|e| {
            let p = e.path();
            match fs::metadata(&p) {
                Ok(md) if md.is_dir() => onnx_bytes(&p),
                Ok(md)
                    if p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.contains(".onnx")) =>
                {
                    md.len()
                }
                _ => 0,
            }
        })
        .sum()
}

/// The size on disk of M's weights, or `None` if they are not cached.
///
/// A **proxy, not a measurement**, and the field carrying it is named
/// `weightFile` so nothing reads it as residency: ORT loads, and may pre-pack,
/// these bytes, and exposes no way to ask what that came to.
///
/// Sums every `.onnx*` file in the snapshot, because the large multilingual models
/// keep their weights in a 2.2 GB `model.onnx_data` beside a 546 kB `model.onnx` —
/// taking only the first would report half a megabyte for the largest model here.
fn weight_bytes(m: &'static Model) -> Option<u64> {
    let total = onnx_bytes(&model_cache_root(m).ok()?.join("snapshots"));
    // Zero means "not cached", which is a different answer from "cached and
    // empty" — and only the first can happen.
    (total > 0).then_some(total)
}

/// Whether every weights file fastembed will ask for is already on disk.
///
/// **Not the same question as `weight_bytes`, and the difference is a download
/// in progress.** That one sums the `.onnx*` bytes it can find, so *any* of them
/// makes it answer yes — and `e5-large` is `model.onnx` at 546 kB beside
/// `model.onnx_data` at 2.2 GB, fetched one after the other. Between them, the
/// small one is on disk and the large one is minutes away, and a check that only
/// weighed the bytes would call that cached.
///
/// The file names come from fastembed's own `ModelInfo`, so this asks rather
/// than curates, and they are exactly the names hf-hub writes the snapshot
/// pointer under: it renames the temp file into `blobs/` and only then creates
/// `snapshots/<rev>/<name>` (hf-hub sync.rs:817-828), so a pointer that exists
/// is a file that finished. `exists` follows the symlink, which is what makes a
/// dangling one read as absent.
///
/// Fails **open** on anything it cannot work out — no metadata, no cache root,
/// an unreadable directory — because a wrong "yes" costs a load that blocks
/// briefly and a wrong "no" refuses a search that would have worked.
fn weights_cached(m: &Model) -> bool {
    let Some(info) =
        TextEmbedding::list_supported_models().into_iter().find(|i| i.model == m.which)
    else {
        return true;
    };
    let Ok(root) = model_cache_root(m) else { return true };
    let wanted: Vec<&String> =
        std::iter::once(&info.model_file).chain(info.additional_files.iter()).collect();
    all_present(&root.join("snapshots"), &wanted)
}

/// Whether each of FILES exists under some revision in SNAPS.
///
/// Its own function so the partial-download case can be tested without a
/// gigabyte in the cache — the same reason `onnx_bytes` is one.
///
/// "Some revision" rather than "one revision": a re-upload leaves two, and
/// spreading the answer across them errs towards saying yes, which is the
/// direction this is allowed to be wrong in.
fn all_present(snaps: &Path, files: &[&String]) -> bool {
    let Ok(entries) = fs::read_dir(snaps) else { return false };
    let revs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    !revs.is_empty() && files.iter().all(|f| revs.iter().any(|r| r.join(f.as_str()).exists()))
}

fn find_tokenizer(m: &Model) -> Result<PathBuf> {
    let snaps = model_cache_root(m)?.join("snapshots");
    for e in fs::read_dir(&snaps).with_context(|| format!("reading {}", snaps.display()))? {
        let p = e?.path().join("tokenizer.json");
        if p.exists() {
            return Ok(p);
        }
    }
    Err(anyhow!("no tokenizer.json under {}", snaps.display()))
}

/// The tokenizer belonging to M, fetching the model if it is not cached yet.
///
/// It must be **that** model's tokenizer: the 512-token limit is enforced with
/// it, and BGE's WordPiece and E5's XLM-RoBERTa disagree wildly on how many
/// tokens a German sentence is.  This used to be hardcoded to BGE, which counted
/// every other model's text with the wrong vocabulary and never said so.
fn tokenizer_for(m: &Model) -> Result<tokenizers::Tokenizer> {
    let path = match find_tokenizer(m) {
        Ok(p) => p,
        // Not cached: chunking runs before embedding, so the download that would
        // have happened later has to happen now.
        Err(_) => {
            // Announced by `cmd_index` before it calls here, which is the one
            // place that both knows the size and holds a journal.
            let _ = model_with(m.which.clone(), None, false)?;
            find_tokenizer(m)?
        }
    };
    tokenizers::from_file(&path).map_err(|e| anyhow!("loading tokenizer {}: {e}", path.display()))
}

/// The vault argument, rejecting a flag standing in its place.
///
/// Without this a forgotten path makes the *flag* the vault: `index --model
/// e5-small` walked a directory called `--model` and failed several layers down
/// with "No such file or directory".
/// `--model NAME` from the arguments, or the default.  FROM is where this
/// subcommand's flags start.
/// Reject a flag this subcommand does not take, rather than ignoring it.
///
/// A flag that is silently dropped looks exactly like a flag that had no effect,
/// which has already cost this project twice: `--fold` was accepted and ignored
/// for a whole session, and `--lang-keyword` outlived its own removal. Values
/// are never scanned, only tokens starting with `--`.
fn reject_unknown_flags(args: &[String], from: usize, allowed: &[&str]) -> Result<()> {
    for a in args.iter().skip(from) {
        if a.starts_with("--") && !allowed.contains(&a.as_str()) {
            return Err(match allowed {
                [] => anyhow!("unknown option `{a}`; this command takes no options"),
                _ => anyhow!("unknown option `{a}`; this command takes {}", allowed.join(", ")),
            });
        }
    }
    Ok(())
}

/// The value following FLAG, if it is there.
fn flag_value<'a>(args: &'a [String], from: usize, flag: &str) -> Option<&'a str> {
    let i = args.iter().skip(from).position(|a| a == flag)?;
    args.get(from + i + 1).map(String::as_str)
}

/// Just the exclusion hash out of a manifest, and nothing else.
///
/// A query path must not pay to build the per-note maps beside it, and serde
/// skips every field no struct asks for.
#[derive(Deserialize)]
struct StoredExcludes {
    #[serde(default)]
    exclude: u64,
}

/// Read a manifest just far enough to learn what policy it was written under.
fn stored_hash<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

fn model_arg(args: &[String], from: usize) -> Result<&'static Model> {
    match args.iter().skip(from).position(|a| a == "--model") {
        Some(i) => model_named(args.get(from + i + 1).map(String::as_str).unwrap_or("")),
        None => model_named(DEFAULT_MODEL),
    }
}

fn vault_arg<'a>(args: &'a [String], usage: &str) -> Result<&'a Path> {
    match args.get(2).map(String::as_str) {
        Some(v) if !v.starts_with('-') => Ok(Path::new(v)),
        Some(v) => Err(anyhow!("expected a vault directory, got `{v}`\nusage: {usage}")),
        None => Err(anyhow!("usage: {usage}")),
    }
}

/// Print the chunks a file produces, without embedding — for checking chunking
/// decisions (boundaries, overlap, headings) without paying for a full index.
/// Preview what an index will actually store, for the index you name.
///
/// The two differ in more than one way now — the semantic side re-splits at 512
/// tokens and drops block bodies, the lexical side does neither — so a preview
/// that showed one of them while claiming to show "the chunking" would be worse
/// than none.  Language is no longer one of the differences: both indexes record
/// one, so both previews classify.  Bare is semantic, `--lexical` is the word
/// index, as everywhere else.
fn cmd_chunks(
    vault: &Path,
    needle: &str,
    lang: &LangConfig,
    m: &Model,
    cfg: &Config,
    target: Target,
    j: &mut Journal,
) -> Result<()> {
    let tok = tokenizer_for(m)?;
    println!(
        "previewing the {} index",
        match target {
            Target::Semantic => "semantic",
            Target::Lexical => "lexical",
        }
    );
    let Walk { notes, files, .. } = walk_notes(vault, target)?;
    for f in files.iter().filter(|f| f.to_string_lossy().contains(needle)) {
        let text = fs::read_to_string(f)?;
        let measure = |s: &str| n_tokens(&tok, s);
        // Each index is previewed in its own unit, because each is packed in
        // its own: showing a lexical preview cut to token boundaries would be
        // showing something that never reaches disk.
        let semantic = Budget { measure: &measure, prefix: Some(m.passage) };
        let budget = match target {
            Target::Semantic => &semantic,
            Target::Lexical => &LEXICAL_BUDGET,
        };
        let chunks = chunk_file(
            f,
            &rel_path(&notes, f),
            &text,
            // Both previews read a note's `# ltex:` now, because both indexes do.
            // This was gated on the lexical target while only that index recorded
            // a language, and leaving the gate would make a semantic preview
            // print `lang=` empty for every chunk — a preview that lies about the
            // one field the change is about.
            Some(&mut Lang { cfg: lang, journal: j }),
            cfg,
            target,
            budget,
        );
        println!("\n=== {} — {} chunks", f.display(), chunks.len());
        for (i, c) in chunks.iter().enumerate() {
            let full = format!("{}\n{}", c.heading, c.text);
            println!(
                "\n--- [{i}] L{} · {} tok · {} chars · lang={} · {}",
                c.heading_line,
                n_tokens(&tok, &full),
                c.text.len(),
                c.lang,
                c.heading.split(" > ").last().unwrap_or("")
            );
            println!("    head: {:?}", c.text.chars().take(60).collect::<String>());
            println!(
                "    tail: {:?}",
                c.text.chars().rev().take(60).collect::<String>().chars().rev().collect::<String>()
            );
        }
    }
    Ok(())
}

/// Lexical search: exact words, phrases and boolean operators, over the same
/// chunks the semantic index describes.
///
/// A separate command rather than a mode of `search`, deliberately.  The two
/// honour the same `tag:`/`dir:`/`todo:` predicates, but a phrase or a boolean
/// means nothing to an embedding, so a fused ranking would mix results that
/// honoured the query with results that could not.  Fusing them is a later
/// decision, to be made once there is evidence it helps.
fn cmd_lexical(
    vault: &Path,
    query: &str,
    lim: Limits,
    merge: bool,
    conjunction: bool,
    json: bool,
) -> Result<()> {
    let dir = state_dir(vault);
    // The analyzer comes from the index's own metadata, not from the corpus:
    // tokens produced by one analyzer cannot be queried with another, and the
    // stored key is the only record of which one built this index.
    let stored = lexical::stored_key(&dir)
        .ok_or_else(|| anyhow!("no lexical index in {} — run `index --lexical`", dir.display()))?;
    let analyzer = lexical::Analyzer::from_key(&stored)
        .ok_or_else(|| anyhow!("unreadable lexical index — run `index --lexical`"))?;
    let notes = notes_root(vault)?;
    warn_stale_excludes(
        vault,
        &notes,
        Target::Lexical,
        stored_hash::<StoredExcludes>(&lex_manifest_path(&dir)).map(|m| m.exclude),
    );
    let mut f = parse_query(query);
    f.relative_to(&notes)?;
    if !f.is_empty() && !json {
        println!("filter: {}", describe_filters(&f));
    }
    let t = Instant::now();
    // Generous, because grouping collapses many chunks into one node: a single
    // well-matching note can otherwise fill the whole candidate pool and hide
    // every other note.  Scaled by both caps, since raising either one asks for
    // more of the corpus to be considered before the grouping thins it out.
    let pool = lim.files.saturating_mul(lim.per_file).saturating_mul(25).max(100);
    let hits = lexical::search(&dir, &f, pool, conjunction, &analyzer)?;
    let el = t.elapsed();
    let hits: Vec<(f32, &Chunk)> = hits.iter().map(|(s, c)| (*s, c)).collect();
    if json {
        // No baseline: BM25 scores are unbounded, so there is nothing to
        // standardise them against.
        println!("{}", hits_json(&notes, &hits, lim, merge, None));
        return Ok(());
    }
    if hits.is_empty() {
        println!("no match");
        return Ok(());
    }
    report(&notes, &hits, lim, merge, None);
    eprintln!("\n[lexical search {:.1}ms]", el.as_secs_f64() * 1000.0);
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("index") => {
            let vault = vault_arg(&args, "index <vault> [--lexical|--both] [--model NAME]")?;
            // `--incremental` is the default; accepted so a script can say so.
            let full = args.iter().skip(3).any(|a| a == "--full");
            // `--rehash` reads and hashes every note, ignoring stamps: the
            // backstop for a change that left mtime untouched.
            let rehash = args.iter().skip(3).any(|a| a == "--rehash");
            reject_unknown_flags(
                &args,
                3,
                &["--full", "--rehash", "--lexical", "--both", "--model"],
            )?;
            // Same convention as `search`: bare is semantic, `--lexical` is the
            // word index, and the two are separate artifacts built separately.
            // `--both` is one command for the Emacs side to call.
            let lexical = args.iter().skip(3).any(|a| a == "--lexical");
            let both = args.iter().skip(3).any(|a| a == "--both");
            let model = match args.iter().skip(3).position(|a| a == "--model") {
                Some(i) => model_named(args.get(i + 4).map(String::as_str).unwrap_or(""))?,
                None => model_named(DEFAULT_MODEL)?,
            };
            let mut j = Journal::cli();
            // No `--config` here.  The policy is the vault's own file, so a
            // flag naming another one would build an index that disagrees with
            // that file and be refused on the next run.  `chunks` keeps the
            // flag, where it is a dry run that writes nothing.
            let cfg = resolve_config(vault, &notes_root(vault)?, None)?;
            let lang = LangConfig { languages: cfg.languages.clone() };
            if !full {
                if both || !lexical {
                    check_config(
                        recorded_policy(&semantic_dir(vault, model)),
                        &cfg,
                        Target::Semantic,
                        CLI_REMEDY,
                    )?;
                }
                if both || lexical {
                    check_config(
                        recorded_lex_policy(&state_dir(vault)),
                        &cfg,
                        Target::Lexical,
                        CLI_REMEDY,
                    )?;
                }
            }
            // Held across both indexes, and dropped when this scope ends: an
            // editor's resident server may be writing the same vault, and
            // `save_index` stages at fixed paths.  Taken after `check_config` so
            // a refused policy is still refused instantly rather than queueing
            // behind someone else's run.
            let _claim = Claim::on(vault)?;
            // Once, for whichever indexes are about to run: both record a
            // language now, and a `--both` run that prepared per index would
            // announce an unknown language code twice.
            prepare_lang(&lang, &mut j)?;
            if both || !lexical {
                cmd_index(vault, full, rehash, model, &cfg, &mut j, None, &Cancel::default())?;
            }
            if both || lexical {
                cmd_index_lexical(
                    vault,
                    full,
                    rehash,
                    &lang,
                    cfg.fold_diacritics,
                    &cfg,
                    &mut j,
                    &Cancel::default(),
                )?;
            }
            Ok(())
        }
        Some("search") => {
            let vault = vault_arg(&args, "search <vault> <query> [k] [--lexical] [--json]")?;
            let query = args
                .get(3)
                .ok_or_else(|| anyhow!("usage: search <vault> <query> [k] [--lexical]"))?;
            // One command, two rankings, never mixed.  A shared entry point is
            // not the same as a fused result list: `--lexical` returns purely
            // word-ranked hits, `search` alone purely meaning-ranked ones.
            reject_unknown_flags(
                &args,
                4,
                &["--lexical", "--any", "--json", "--model", "--per-file", "--merge-by-section"],
            )?;
            // `k` bounds the notes; `--per-file` bounds how much of the list any
            // one of them may take.  A vault kept in a few large files wants the
            // second raised — see the manual.
            let per_file = if args.iter().skip(4).any(|a| a == "--per-file") {
                let v = flag_value(&args, 4, "--per-file")
                    .ok_or_else(|| anyhow!("--per-file wants a number after it"))?;
                match v.parse::<usize>() {
                    // Zero would return an empty list rather than an error,
                    // which reads as "nothing matched".
                    Ok(0) => return Err(anyhow!("--per-file 0 would show nothing")),
                    Ok(n) => n,
                    Err(_) => return Err(anyhow!("--per-file wants a number, not `{v}`")),
                }
            } else {
                DEFAULT_PER_FILE
            };
            let lim = Limits {
                files: args.get(4).and_then(|s| s.parse().ok()).unwrap_or(DEFAULT_FILES),
                per_file,
            };
            // A section divided by the budget answers as several passages, each
            // with its own span.  This folds them back into one result.
            let merge = args.iter().skip(4).any(|a| a == "--merge-by-section");
            let lexical = args.iter().skip(4).any(|a| a == "--lexical");
            // Structured output for an editor: the same hits, without prose to
            // parse back out.
            let json = args.iter().skip(4).any(|a| a == "--json");
            // Selects which index to search when several models are built.
            let want = match args.iter().skip(4).position(|a| a == "--model") {
                Some(i) => Some(model_named(args.get(i + 5).map(String::as_str).unwrap_or(""))?),
                None => None,
            };
            if lexical {
                let conjunction = !args.iter().skip(4).any(|a| a == "--any");
                cmd_lexical(vault, query, lim, merge, conjunction, json)
            } else {
                cmd_search(vault, query, lim, merge, want, json)
            }
        }
        Some("chunks") => {
            let vault = vault_arg(&args, "chunks <vault> <path-substring>")?;
            let needle = args.get(3).map(String::as_str).unwrap_or("");
            reject_unknown_flags(&args, 3, &["--model", "--config", "--lexical"])?;
            // `--config` here is a dry run: try a policy without storing it or
            // paying for a reindex to find out what it would do.
            let given = flag_value(&args, 3, "--config").map(PathBuf::from);
            let mut j = Journal::cli();
            let cfg = resolve_config(vault, &notes_root(vault)?, given.as_deref())?;
            let lang = LangConfig { languages: cfg.languages.clone() };
            prepare_lang(&lang, &mut j)?;
            let target = if args.iter().skip(3).any(|a| a == "--lexical") {
                Target::Lexical
            } else {
                Target::Semantic
            };
            cmd_chunks(vault, needle, &lang, model_arg(&args, 3)?, &cfg, target, &mut j)
        }
        Some("serve") => serve::serve(),
        // The Emacs package ships from this repo and moves with it, so the two
        // are one release.  This is how the package checks it is talking to its
        // own binary — before it starts one, where `status` cannot answer.
        Some("--version") | Some("-V") | Some("version") => {
            println!("{}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        // What a vault has and what is wrong with it, for a person. `status`
        // over the wire answers what it has, for a program; this is the other
        // question and it may cost more to answer.
        Some("doctor") => {
            let vault = vault_arg(&args, "doctor <vault> [--json]")?;
            reject_unknown_flags(&args, 3, &["--json"])?;
            let json = args.iter().skip(3).any(|a| a == "--json");
            let report = doctor::Report::on(vault);
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                doctor::print(&report, &mut io::stdout())?;
            }
            // A problem is reported by the exit status too, so a script or a
            // cron job can act on it without reading the JSON.
            if report.healthy() {
                Ok(())
            } else {
                std::process::exit(1)
            }
        }
        Some("models") => {
            reject_unknown_flags(&args, 2, &[])?;
            // With a vault, say which of them are actually built for it.
            let built = args
                .get(2)
                .map(|v| built_models(Path::new(v)).iter().map(|m| m.name).collect::<Vec<_>>());
            // `status` inline, as in the row below, so the two formats match.
            println!("{:<14} {:>5}  {:<14}  status", "name", "dim", "trained on");
            for m in MODELS {
                let status = match &built {
                    Some(b) if b.contains(&m.name) => "built",
                    Some(_) => "",
                    None => "",
                };
                let dflt = if m.name == DEFAULT_MODEL { "default" } else { "" };
                println!("{:<14} {:>5}  {:<14}  {status} {dflt}", m.name, m.dim, m.about);
            }
            if built.is_none() {
                println!("\nPass a vault to see which are built for it.");
            }
            // With the notes possibly elsewhere, this is the only place that
            // says what an index describes — the directory alone no longer
            // tells you, which is the point of allowing the split at all.
            if let Some(v) = args.get(2) {
                let vault = Path::new(v);
                println!("\nIndex in {}", state_dir(vault).display());
                match notes_root(vault) {
                    Ok(notes) => {
                        if notes != vault {
                            println!("Notes in {} (said by {VAULT_FILE})", notes.display());
                        }
                        // The rules are the user's own file, so say where it is
                        // and how much it holds.  Nothing at all when there is
                        // no such file: a vault that excludes nothing is the
                        // ordinary case, and its owner knows.
                        match Excludes::read(vault, &notes) {
                            Ok(ex) if !ex.is_empty() => println!(
                                "Exclusion list: {} rule{} from {}",
                                ex.len(),
                                if ex.len() == 1 { "" } else { "s" },
                                user_file(vault, &notes, IGNORE_FILE).unwrap_or_default().display()
                            ),
                            Ok(_) => {}
                            Err(e) => println!("Exclusion list: {e:#}"),
                        }
                    }
                    Err(e) => println!("Notes: {e}"),
                }
            }
            println!(
                "\nEach model keeps its own index under .org-semantic/semantic/<model>/, so\n\
                 several can be built side by side and compared without re-embedding.\n\
                 `search --model NAME` picks between them."
            );
            // Where the weights are is the one thing about them not visible from
            // the vault, and it is gigabytes.  Naming the resolved directory also
            // says which of the two variables won, without explaining the rule.
            println!(
                "\nDownloaded to {} (models) and {} (the language classifier).\n\
                 Set ORG_SEMANTIC_CACHE_HOME to put both somewhere else; it \
                 replaces $XDG_CACHE_HOME\nfor this tool alone.",
                cache_dir().display(),
                xdg_cache().join("org-semantic").display()
            );
            Ok(())
        }
        Some("tokens") => {
            let vault = vault_arg(&args, "tokens <vault> [limit]")?;
            reject_unknown_flags(&args, 3, &["--model"])?;
            let limit = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(512);
            cmd_tokens(vault, limit, model_arg(&args, 3)?)
        }
        Some("bench") => {
            let vault = vault_arg(&args, "bench <vault> [n] [config]")?;
            reject_unknown_flags(&args, 3, &[])?;
            let n = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(500);
            let cfg = args.get(4).map(String::as_str).unwrap_or("cpu512");
            cmd_bench(Path::new(vault), n, cfg)
        }
        // Asking for help is not an error: it goes to stdout and exits 0.
        Some("-h") | Some("--help") | Some("help") => {
            println!("{USAGE}");
            Ok(())
        }
        _ => Err(anyhow!("{USAGE}")),
    }
}

// ═══════════════════════════════════════════════════════════════════ tests

#[cfg(test)]
mod tests {
    use super::*;

    /// `chunk_file` reads a note's own `# ltex:` only for the lexical index, and
    /// reports a bad one through a journal.  A macro rather than a function so
    /// the journal is a temporary at the call site, living exactly as long as
    /// the `chunk_file` call that borrows it.
    macro_rules! speaking {
        ($cfg:expr) => {
            Some(&mut Lang { cfg: $cfg, journal: &mut Journal::quiet() })
        };
    }

    /// A stand-in for the tokenizer: one "token" per whitespace-separated word.
    /// Keeps these tests independent of a 129 MB model download, and the
    /// invariants under test are about the packing logic, not about BGE's
    /// vocabulary.
    fn words(s: &str) -> usize {
        s.split_whitespace().count()
    }

    /// Paragraphs from a blank-line-separated string, numbered from line 1.
    /// The packing tests are about packing, so the numbers only need to exist.
    fn as_paras(text: &str) -> Vec<Para> {
        let mut out = Vec::new();
        let mut open = false;
        for (i, line) in text.lines().enumerate() {
            add_line(&mut out, &mut open, i + 1, line);
        }
        out
    }

    /// The pieces' text run together, for asserting a hard split lost nothing.
    fn joined(pieces: &[Piece]) -> String {
        pieces.iter().map(|p| p.text.as_str()).collect()
    }

    /// One paragraph, for the `hard_split` tests.
    fn one_para(text: &str) -> Para {
        Para { start: 1, end: 1, text: text.to_string() }
    }

    fn para(word: &str, n: usize) -> String {
        std::iter::repeat_n(word, n).collect::<Vec<_>>().join(" ")
    }

    // ---------------------------------------------------------- primitives

    #[test]
    fn heading_level_counts_stars_and_needs_a_space() {
        assert_eq!(heading_level("* Top"), Some(1));
        assert_eq!(heading_level("*** Deep"), Some(3));
        assert_eq!(heading_level("*bold* not a heading"), None);
        assert_eq!(heading_level("no stars"), None);
        assert_eq!(heading_level("*"), None);
    }

    /// Regression: the first full run panicked here on `start — =modified-stamp=`,
    /// because byte 8 of that line falls inside the em-dash.
    #[test]
    fn strip_prefix_ci_survives_multibyte_at_the_boundary() {
        assert_eq!(strip_prefix_ci("start — dash", "#+title:"), None);
        assert_eq!(strip_prefix_ci("→→→", ":ID:"), None);
        assert_eq!(strip_prefix_ci("#+TITLE: X", "#+title:"), Some(" X"));
        assert_eq!(strip_prefix_ci("ab", "#+title:"), None);
    }

    // ------------------------------------------------------------ chunking

    fn chunks_of(text: &str) -> Vec<Chunk> {
        chunk_file(
            Path::new("/vault/Note.org"),
            "Note.org",
            text,
            None,
            &Config::default(),
            Target::Semantic,
            &UNSPLIT,
        )
    }

    #[test]
    fn file_id_is_inherited_and_overridden_per_heading() {
        let c = chunks_of(
            ":PROPERTIES:\n:ID: file-uuid\n:END:\n#+title: T\n\nintro\n\n\
             * One\nbody one\n\n* Two\n:PROPERTIES:\n:ID: two-uuid\n:END:\nbody two\n",
        );
        assert_eq!(c[0].id.as_deref(), Some("file-uuid"), "preamble takes the file ID");
        assert_eq!(c[1].id.as_deref(), Some("file-uuid"), "heading without its own inherits");
        assert_eq!(c[2].id.as_deref(), Some("two-uuid"), "heading with a drawer overrides");
    }

    #[test]
    fn heading_path_uses_title_and_nesting_and_drops_tags() {
        let c = chunks_of("#+title: My Note\n* Section :work:urgent:\nbody\n\n** Sub\ndeeper\n");
        assert_eq!(c[0].heading, "My Note > Section");
        assert_eq!(c[1].heading, "My Note > Section > Sub");
    }

    /// A heading with no text and no subheading is a passage of its own, and
    /// so is a note with no heading and no text.  A parent heading and the
    /// empty text above the first heading are not.
    #[test]
    fn a_heading_with_no_text_and_no_subheading_is_a_passage() {
        let c = chunks_of(
            "#+title: Tasks\n* Inbox\n** TODO Call Bob\n** TODO Renew passport\n\
             :PROPERTIES:\n:ID: renew\n:END:\n* Notes\nsome text\n* Last\n",
        );
        let headings: Vec<&str> = c.iter().map(|x| x.heading.as_str()).collect();
        assert_eq!(
            headings,
            [
                "Tasks > Inbox > Call Bob",
                "Tasks > Inbox > Renew passport",
                "Tasks > Notes",
                "Tasks > Last"
            ],
            "no passage for the title or for Inbox"
        );
        assert_eq!((c[0].heading_line, c[0].start_line, c[0].end_line), (3, 3, 3));
        assert_eq!(c[0].text, "");
        assert_eq!(c[0].todo.as_deref(), Some("TODO"));
        assert_eq!(c[1].id.as_deref(), Some("renew"), "a drawer is not text");
        assert_eq!(c[3].heading_line, 10, "the last heading of the file counts too");
        let only = chunks_of("#+title: Empty\n");
        assert_eq!(only.len(), 1, "a note with only a title is found by its title");
        assert_eq!(only[0].heading, "Empty");
        assert_eq!((only[0].start_line, only[0].end_line), (1, 1));
    }

    /// A `# ltex:` line under a heading ends no section, so it makes no second
    /// passage for that heading.
    #[test]
    fn an_ltex_line_under_a_heading_makes_no_second_passage() {
        let cfg = LangConfig::parse("en-US");
        let c = chunk_file(
            Path::new("/v/N.org"),
            "N.org",
            "* Eins\n# ltex: language=de-DE\nText\n",
            speaking!(&cfg),
            &Config::default(),
            Target::Lexical,
            &UNSPLIT,
        );
        assert_eq!(c.len(), 1, "{c:?}");
        assert_eq!(c[0].text, "Text");
    }

    #[test]
    fn heading_inside_a_dropped_block_ends_the_block() {
        // Org reads a column-0 `* ' as a headline even inside a block, which is
        // why it comma-escapes one there.  The headline clears the paragraphs,
        // so the block's placeholder index must not survive it.
        let c = chunks_of(
            "* One\nintro\n\n#+begin_example\nbody\n\n* Two\nafter\n#+end_example\n\ntail\n",
        );
        let last = c.last().unwrap();
        assert_eq!(last.heading, "Note > Two");
        assert!(last.text.contains("after") && last.text.contains("tail"));
    }

    #[test]
    fn lines_inside_a_block_do_not_describe_the_note() {
        // Org comma-escapes `#+' lines in a block but not a drawer, so a block
        // showing a drawer is common.  Its title, id and tags are the block's
        // text, not the note's.
        let note = "#+title: Real\n* One\n:PROPERTIES:\n:ID: real-id\n:END:\nintro\n\n\
                    #+begin_example\n#+title: Fake\n#+filetags: :fake:\n\
                    :PROPERTIES:\n:ID: fake-id\n:END:\nbody\n#+end_example\n\nafter\n";
        for target in [Target::Semantic, Target::Lexical] {
            let c = chunk_file(
                Path::new("/vault/Note.org"),
                "Note.org",
                note,
                None,
                &Config::default(),
                target,
                &UNSPLIT,
            );
            assert_eq!(c.len(), 1, "{target:?}: {c:?}");
            assert_eq!(c[0].heading, "Real > One", "{target:?}");
            assert_eq!(c[0].id.as_deref(), Some("real-id"), "{target:?}");
            assert!(c[0].tags.is_empty(), "{target:?}: {:?}", c[0].tags);
            assert!(c[0].text.contains("after"), "{target:?}: {}", c[0].text);
        }
        // The word index keeps the block's text, drawer lines included.
        let lex = chunk_file(
            Path::new("/vault/Note.org"),
            "Note.org",
            note,
            None,
            &Config::default(),
            Target::Lexical,
            &UNSPLIT,
        );
        assert!(lex[0].text.contains(":ID: fake-id"), "{}", lex[0].text);
    }

    #[test]
    fn an_ltex_line_inside_a_block_switches_no_language() {
        let cfg = LangConfig::parse("en-US");
        let c = chunk_file(
            Path::new("/v/N.org"),
            "N.org",
            "* One\nalpha\n\n#+begin_src sh\n# ltex: language=de-DE\necho\n#+end_src\n\nbeta\n",
            speaking!(&cfg),
            &Config::default(),
            Target::Lexical,
            &UNSPLIT,
        );
        assert_eq!(c.len(), 1, "the section is not divided: {c:?}");
        assert_eq!(c[0].lang, "en-US");
        assert!(c[0].text.contains("# ltex: language=de-DE"), "{}", c[0].text);
    }

    #[test]
    fn a_headline_ends_a_run_of_fixed_width_lines() {
        // Without the reset, the second run counted as the first one going on,
        // and the section under `Two' got no placeholder for it.
        let c = chunks_of("* One\nintro\n: a\n* Two\n: b\nafter\n");
        let two = c.iter().find(|x| x.heading == "Note > Two").unwrap();
        assert!(two.text.contains("[example]"), "{}", two.text);
    }

    #[test]
    fn markup_is_not_embedded() {
        let c = chunks_of("#+title: T\n:PROPERTIES:\n:ID: x\n:END:\n#+filetags: :a:\nreal text\n");
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].text.trim(), "real text");
        assert!(!c[0].text.contains(":ID:"), "drawer contents must not reach the embedder");
        assert!(!c[0].text.contains("#+filetags"));
    }

    #[test]
    fn line_points_at_the_heading_that_owns_the_chunk() {
        let c = chunks_of("#+title: T\n\npreamble\n\n* First\nalpha\n\n* Second\nbeta\n");
        assert_eq!(c[1].heading, "T > First");
        assert_eq!(c[1].heading_line, 5);
        assert_eq!(c[2].heading_line, 8);
    }

    // --------------------------------------------------------------- spans

    /// Every construct whose span could be wrong, in one note.  The last
    /// section's paragraphs are long enough to divide under a real budget —
    /// `room` has a floor of 32, so a toy budget would never split anything.
    fn spanned_note() -> String {
        format!(
            "#+title: Spans\n\nPreamble prose.\n\n\
             * First\nAbove the block.\n\n\
             #+begin_src bash\necho hello\necho world\n#+end_src\n\n\
             Below the block.\n\n\
             * Second\n{}\n\n{}\n\n{}\n\n{}\n",
            para("alpha", 20),
            para("beta", 20),
            para("gamma", 20),
            para("delta", 20)
        )
    }

    fn spanned(budget: usize) -> Vec<Chunk> {
        let cfg = Config {
            chunk: Chunking { semantic_tokens: budget, ..Chunking::default() },
            ..Config::default()
        };
        chunk_file(
            Path::new("/v/n.org"),
            "n.org",
            &spanned_note(),
            None,
            &cfg,
            Target::Semantic,
            &WORDS,
        )
    }

    /// The span has to cover the passage: whatever the chunk kept must be found
    /// in the raw lines it points at. This is the property the whole design
    /// rests on — a preview is read from these lines, so if they do not contain
    /// the passage, the preview is of something else.
    #[test]
    fn a_span_covers_the_lines_its_text_came_from() {
        let note = spanned_note();
        let lines: Vec<&str> = note.lines().collect();
        // Both the undivided case and the divided one, since dividing is where
        // a span could start pointing at the wrong paragraph.
        for c in spanned(200).into_iter().chain(spanned(45)) {
            assert!(c.start_line >= 1 && c.end_line >= c.start_line, "{c:?}");
            assert!(c.end_line <= lines.len(), "span past the end of the file: {c:?}");
            let raw = lines[c.start_line - 1..c.end_line].join("\n");
            for line in c.text.lines() {
                // A placeholder stands for text it replaced; by construction it
                // is the one thing not found in the file.
                if line.trim().is_empty() || line.trim_start().starts_with('[') {
                    continue;
                }
                assert!(
                    raw.contains(line.trim()),
                    "line {line:?} is not inside lines {}..{} of the file:\n{raw}",
                    c.start_line,
                    c.end_line
                );
            }
        }
    }

    /// The point of a span being wider than its text: a collapsed block still
    /// spans the block, so the code the index dropped can be read back.
    #[test]
    fn a_collapsed_block_still_spans_the_code_it_replaced() {
        let note = spanned_note();
        let lines: Vec<&str> = note.lines().collect();
        let c = spanned(200)
            .into_iter()
            .find(|c| c.text.contains("[src bash]"))
            .expect("the block should have left a placeholder");
        let raw = lines[c.start_line - 1..c.end_line].join("\n");
        assert!(raw.contains("echo hello") && raw.contains("echo world"), "{raw}");
        assert!(!c.text.contains("echo hello"), "the text itself must not carry the code");
    }

    /// A **kept** body brings its `#+begin_` line into the span with it.
    ///
    /// The marker is never part of the text — nothing is gained by indexing
    /// `#+begin_src sh` — but the span is what a passage is read back over, and
    /// without the marker a passage that begins inside a long block starts at the
    /// first line of code and ends at an `#+end_` with no beginning.  Read back,
    /// that is a block that never opened: org fontifies the code as prose, and a
    /// human sees a stray end marker.
    ///
    /// Found by looking at a rendered passage, not by reading: measured at 6..96
    /// on a 90-line block whose marker was line 5.
    #[test]
    fn a_kept_block_spans_the_line_that_opened_it() {
        // Every kind, because the *policy* differs per kind while the span rule
        // does not: `src` and `example` are kept for words and stood for by a
        // placeholder for meaning, `quote` and `verse` are prose in both, and
        // anything unrecognised is prose until proven otherwise.  A marker is a
        // marker in all of them.
        for kind in ["src sh", "example", "quote", "verse", "aside"] {
            let opener = format!("#+begin_{kind}");
            let note = format!(
                "#+title: T\n* Building\n\n{opener}\nthe body here\nand more\n#+end_{}\n",
                kind.split_whitespace().next().unwrap()
            );
            let lines: Vec<&str> = note.lines().collect();
            for target in [Target::Lexical, Target::Semantic] {
                let cfg = LangConfig::parse("en-US");
                // One call per arm: `speaking!' is a temporary that has to live
                // exactly as long as the call borrowing it, so it cannot be
                // handed through an `if'.
                let c = match target {
                    Target::Lexical => chunk_file(
                        Path::new("/v/n.org"),
                        "n.org",
                        &note,
                        speaking!(&cfg),
                        &Config::default(),
                        target,
                        &UNSPLIT,
                    ),
                    Target::Semantic => chunk_file(
                        Path::new("/v/n.org"),
                        "n.org",
                        &note,
                        None,
                        &Config::default(),
                        target,
                        &UNSPLIT,
                    ),
                };
                let block = c
                    .iter()
                    .find(|c| {
                        c.text.contains("the body here")
                            || c.text.contains("[example]")
                            || c.text.contains("[src sh]")
                    })
                    .unwrap_or_else(|| panic!("{kind} under {target:?} left nothing: {c:?}"));
                assert_eq!(
                    lines[block.start_line - 1],
                    opener,
                    "{kind} under {target:?}: the span must open on the marker"
                );
                // And the marker stays out of the *text*, which is the whole
                // reason the span has to be wider than it.
                assert!(!block.text.contains(&opener), "{kind}: {}", block.text);
            }
        }
    }

    /// A body whose first line is blank still brings its marker.
    ///
    /// `add_line' opens no paragraph for a blank line, so at that point there is
    /// nothing to hand the marker to -- and clearing the note of it after every
    /// line, which the first version did, lost it.  It is cleared when it is
    /// *used*.
    #[test]
    fn a_block_that_opens_on_a_blank_line_keeps_its_marker() {
        let note = "#+title: T\n* Two\n#+begin_src sh\n\nmvn package\n#+end_src\n";
        let lines: Vec<&str> = note.lines().collect();
        let cfg = LangConfig::parse("en-US");
        let c = chunk_file(
            Path::new("/v/n.org"),
            "n.org",
            note,
            speaking!(&cfg),
            &Config::default(),
            Target::Lexical,
            &UNSPLIT,
        );
        let block = c.iter().find(|c| c.text.contains("mvn package")).expect("the body is kept");
        assert_eq!(lines[block.start_line - 1], "#+begin_src sh");
    }

    /// A blank line inside a block does not divide it.
    ///
    /// Org treats a block as one element and its blank lines as body, and this
    /// follows: otherwise a quote of two paragraphs became two chunks, and each
    /// kept only the marker on its own side -- one opening a block it never
    /// closed, the other closing one that never opened.  Measured before the
    /// fix, on a 60-line quote whose markers are lines 3 and 65: 3..33 and
    /// 35..65.
    ///
    /// One paragraph is enough to make it whole everywhere, without widening a
    /// span or dropping a chunk: the packers work paragraph by paragraph, and
    /// `hard_split' -- the only thing that cuts inside one -- gives every
    /// remnant the whole paragraph's span.
    #[test]
    fn a_blank_line_inside_a_block_does_not_divide_it() {
        // Budgeted in words, small enough that two paragraphs cannot share a
        // chunk -- otherwise the packer puts them back together and the two
        // behaviours are indistinguishable, which is what the first draft of
        // this test could not tell apart.
        let cfg = Config {
            chunk: Chunking { semantic_tokens: 8, ..Chunking::default() },
            ..Config::default()
        };
        let body = "first half of the quotation\n\nsecond half of the quotation\n";
        let chunks = |text: String| {
            chunk_file(Path::new("/v/n.org"), "n.org", &text, None, &cfg, Target::Semantic, &WORDS)
        };
        // Bare prose at this budget divides.  That is the control, and without
        // it this test cannot fail.
        let plain = chunks(format!("#+title: T\n* Sayings\n{body}"));
        assert_eq!(plain.len(), 2, "the budget must be small enough to divide: {plain:?}");

        // The same prose inside a quote: one paragraph, so one chunk, whole --
        // and `quote' is kept for meaning as well as words, being prose someone
        // set off rather than machine output.
        let quoted = format!("#+title: T\n* Sayings\n#+begin_quote\n{body}#+end_quote\n");
        let inside = chunks(quoted.clone());
        let lines: Vec<&str> = quoted.lines().collect();
        // It may still be *cut*, since one paragraph can outgrow any budget --
        // but a `hard_split' remnant carries the whole paragraph's span, so what
        // matters, and what is asserted, is that every piece of it is read back
        // as the whole block.  Asserting one chunk instead would be asserting
        // the budget.
        for q in &inside {
            assert_eq!(
                lines[q.start_line - 1],
                "#+begin_quote",
                "every piece opens the block: {q:?}"
            );
            assert_eq!(lines[q.end_line - 1], "#+end_quote", "and closes it: {q:?}");
        }
        // And between them they still hold all of it.
        let all: String = inside.iter().map(|c| c.text.as_str()).collect();
        assert!(all.contains("first half") && all.contains("second half"), "{all:?}");
        // The control divided into pieces with *different* spans, which is the
        // thing a block must not do.
        assert!(
            plain[0].start_line != plain[1].start_line,
            "bare prose divides where a block does not: {plain:?}"
        );
    }

    /// A `#+end_` with nothing that opened it extends no span backwards.
    ///
    /// The malformed-file case, and it needs no code of its own: the marker is
    /// remembered only when one is *seen*, so a stray end is ordinary text and
    /// the paragraph around it keeps its own lines.  Asserted because the
    /// alternative -- reaching back to some earlier line for a beginning that
    /// does not exist -- would be silent and wrong.
    #[test]
    fn a_stray_end_marker_reaches_back_for_nothing() {
        let note = "#+title: T\n* One\nProse that stands alone.\n\n#+end_src\n\nMore prose.\n";
        let cfg = LangConfig::parse("en-US");
        let c = chunk_file(
            Path::new("/v/n.org"),
            "n.org",
            note,
            speaking!(&cfg),
            &Config::default(),
            Target::Lexical,
            &UNSPLIT,
        );
        let hit = c.iter().find(|c| c.text.contains("stands alone")).expect("a chunk");
        assert_eq!(hit.start_line, 3, "the paragraph starts where it starts");
    }

    /// Text above every heading belongs to no section, and points at the top of
    /// the file rather than at nothing.
    #[test]
    fn a_preamble_passage_spans_its_own_lines() {
        let c = spanned(200).into_iter().next().expect("a preamble chunk");
        assert_eq!(c.text.trim(), "Preamble prose.");
        assert_eq!((c.start_line, c.end_line), (3, 3));
        assert_eq!(c.heading_line, 1, "no heading owns it, so it jumps to the top");
    }

    /// A divided section's pieces advance through the file, and overlap where
    /// `carry_over` repeats a paragraph — the spans say so rather than hiding it.
    #[test]
    fn a_divided_section_yields_advancing_spans() {
        let cs: Vec<Chunk> =
            spanned(45).into_iter().filter(|c| c.heading.ends_with("Second")).collect();
        assert!(cs.len() > 1, "four 20-word paragraphs must divide under a 45-word budget");
        for w in cs.windows(2) {
            assert!(w[1].start_line >= w[0].start_line, "pieces must advance: {w:?}");
            assert!(w[1].start_line <= w[0].end_line + 2, "and not skip lines: {w:?}");
        }
    }

    // ------------------------------------------------------------- packing

    #[test]
    fn packs_groups_of_paragraphs_not_single_ones() {
        // Ten 10-word paragraphs against a budget of 35: must split, and each
        // piece should still hold three paragraphs rather than one.
        let body = (0..10).map(|_| para("w", 10)).collect::<Vec<_>>().join("\n\n");
        let pieces = split_to_fit(&as_paras(&body), &words, 35);
        assert!(pieces.len() > 1, "should have split");
        assert!(
            pieces.iter().any(|p| p.text.split("\n\n").count() > 1),
            "pieces must group paragraphs, not isolate them"
        );
    }

    #[test]
    fn overlap_repeats_the_previous_paragraph() {
        let paras: Vec<String> = (0..6).map(|i| format!("p{i} {}", para("w", 20))).collect();
        let pieces = split_to_fit(&as_paras(&paras.join("\n\n")), &words, 60);
        assert!(pieces.len() >= 2);
        // The second piece must begin with the last paragraph of the first.
        let tail_of_first = pieces[0].text.split("\n\n").last().unwrap();
        assert!(
            pieces[1].text.starts_with(tail_of_first),
            "piece 2 should open with piece 1's final paragraph\n1: {:?}\n2: {:?}",
            pieces[0],
            pieces[1]
        );
    }

    #[test]
    fn overlap_is_skipped_when_the_previous_piece_was_one_paragraph() {
        // Two paragraphs, each nearly the whole budget: no overlap is possible
        // without making piece 1 a subset of piece 2.
        let body = format!("{}\n\n{}", para("a", 50), para("b", 50));
        let pieces = split_to_fit(&as_paras(&body), &words, 60);
        assert_eq!(pieces.len(), 2);
        assert!(
            !pieces[1].text.contains("a a a"),
            "must not repeat a whole single-paragraph piece"
        );
    }

    /// The invariant the overlap could plausibly have broken.
    #[test]
    fn overlap_never_pushes_a_piece_over_budget() {
        for budget in [20usize, 37, 60, 100] {
            for sizes in [vec![5; 40], vec![19; 12], vec![3, 30, 4, 28, 5, 25]] {
                let body = sizes
                    .iter()
                    .enumerate()
                    .map(|(i, n)| format!("p{i} {}", para("w", *n)))
                    .collect::<Vec<_>>()
                    .join("\n\n");
                for piece in split_to_fit(&as_paras(&body), &words, budget) {
                    assert!(
                        words(&piece.text) <= budget,
                        "piece of {} words exceeds budget {budget}",
                        words(&piece.text)
                    );
                }
            }
        }
    }

    /// Pack a note under a budget counted in whatever `words` counts.
    fn packed(note: &str, budget: usize) -> Vec<Chunk> {
        let cfg = Config {
            chunk: Chunking { semantic_tokens: budget, ..Chunking::default() },
            ..Config::default()
        };
        chunk_file(Path::new("/v/n.org"), "n.org", note, None, &cfg, Target::Semantic, &WORDS)
    }

    /// The heading is prepended to every piece before it is embedded, so it has
    /// to come out of the budget.  Packing a body to the whole budget and then
    /// adding the heading would hand the model more than it takes, and fastembed
    /// truncates that in silence.
    #[test]
    fn the_heading_comes_out_of_the_budget() {
        let note = format!("#+title: T\n* {}\n{}\n", para("h", 10), para("w", 200));
        let cs = packed(&note, 50);
        assert!(cs.len() > 1, "200 words cannot fit a budget of 50");
        for c in &cs {
            let full = format!("{}\n{}", c.heading, c.text);
            assert!(words(&full) <= 50, "heading + text must fit: {}", words(&full));
        }
    }

    /// The budget covers *everything* that reaches the model, the model's own
    /// prefix included.
    ///
    /// E5 prepends `passage: `; it is in the embedded string and used to be in
    /// neither measurement, covered by a constant 4 that also stood in for the
    /// newline. That worked only because measuring heading and body separately
    /// counts a `[CLS]`/`[SEP]` pair twice and over-counted by 2 the other way.
    /// With the prelude measured, a prefix of any length is simply subtracted.
    #[test]
    fn the_models_prefix_comes_out_of_the_budget_too() {
        let note = format!("#+title: T\n* Heading here\n{}\n", para("w", 200));
        let cfg = Config {
            chunk: Chunking { semantic_tokens: 80, ..Chunking::default() },
            ..Config::default()
        };
        // Long enough that ignoring it would show: ten words of prefix.
        let prefix = "one two three four five six seven eight nine ten ";
        let budget = Budget { measure: &words, prefix: Some(prefix) };
        let cs = chunk_file(
            Path::new("/v/n.org"),
            "n.org",
            &note,
            None,
            &cfg,
            Target::Semantic,
            &budget,
        );
        assert!(cs.len() > 1, "200 words cannot fit a budget of 80");
        for c in &cs {
            let embedded = format!("{prefix}{}\n{}", c.heading, c.text);
            assert!(
                words(&embedded) <= 80,
                "the embedded string is {} words, over the 80-word budget",
                words(&embedded)
            );
        }
    }

    /// A heading longer than the budget used to take the floor, and the chunk
    /// then overran the model — which truncates the *end*, so the body went and
    /// the heading stayed. Now the heading is cut instead, and the passage
    /// survives.
    #[test]
    fn an_over_long_heading_is_cut_so_the_passage_survives() {
        let note =
            format!("#+title: T\n* {}\nThe regulator oscillates at 1.4 Hz.\n", para("h", 300));
        let cs = packed(&note, 100);
        assert_eq!(cs.len(), 1);
        let c = &cs[0];

        assert!(c.heading.starts_with("T > h h h"), "the full path is kept for display");
        assert!(words(&c.heading) > 100, "and it really is over the budget");

        let embedded = c.embed_heading.as_deref().expect("it must have been cut");
        assert!(embedded.ends_with('…'), "and marked as cut: {embedded:?}");
        let whole = format!("{embedded}\n{}", c.text);
        assert!(words(&whole) <= 100, "{} words over a 100-word budget", words(&whole));
        assert!(c.text.contains("regulator"), "the passage is what had to survive");
    }

    /// The body's share is what decides how much of a badly-headed note
    /// survives, and it must adapt rather than dictate a minimum budget.
    #[test]
    fn the_body_keeps_its_share_of_whatever_the_budget_is() {
        // A generous budget gives the flat share.
        assert_eq!(body_share(350), MIN_BODY);
        // A small one gives half, rather than being swallowed whole.
        assert_eq!(body_share(100), 50);
        assert!(body_share(2) >= 1, "never zero, or nothing fits and hard_split runs away");

        // And the guarantee holds through an actual cut: the passage gets its
        // share, so a pathological note is not chopped into fragments.
        let note = format!("#+title: T\n* {}\n{}\n", para("h", 400), para("w", 300));
        let cs = packed(&note, 200);
        for c in &cs {
            let embedded = format!("{}\n{}", c.embed_heading.as_deref().unwrap(), c.text);
            assert!(words(&embedded) <= 200);
        }
        assert!(
            cs.iter().all(|c| words(&c.text) >= 50 || cs.len() == 1),
            "each passage gets the body's share, not a sentence: {:?}",
            cs.iter().map(|c| words(&c.text)).collect::<Vec<_>>()
        );
    }

    /// And an ordinary heading is left exactly alone — this must never fire on
    /// a real note.
    #[test]
    fn an_ordinary_heading_is_not_touched() {
        let cs = packed("#+title: T\n* A perfectly normal heading\nSome prose.\n", 100);
        assert_eq!(cs[0].embed_heading, None);
    }

    /// And a section already within budget is left whole, with its metadata.
    #[test]
    fn a_section_within_budget_is_left_whole() {
        let cs = packed("#+title: T\n* H\nshort body\n", 50);
        assert_eq!(cs.len(), 1);
        assert_eq!(cs[0].text.trim(), "short body");
        assert_eq!(cs[0].heading_line, 2, "the heading's own line");
    }

    /// Each index is packed in its own unit, so one budget cannot govern both:
    /// the same note divides differently for words than for characters.
    #[test]
    fn each_index_is_packed_in_its_own_unit() {
        let note = format!("#+title: T\n* H\n{}\n", para("word", 100));
        let cfg = Config {
            chunk: Chunking { semantic_tokens: 20, lexical_chars: 10_000 },
            ..Config::default()
        };
        let at = |target, b: &Budget| {
            chunk_file(
                Path::new("/v/n.org"),
                "n.org",
                &note,
                speaking!(&LangConfig::default()),
                &cfg,
                target,
                b,
            )
            .len()
        };
        assert!(at(Target::Semantic, &WORDS) > 1, "100 words exceed a 20-word budget");
        assert_eq!(at(Target::Lexical, &LEXICAL_BUDGET), 1, "but not 10,000 characters");
    }

    #[test]
    fn hard_split_is_lossless_and_within_budget() {
        let para = para("word", 500);
        let pieces = hard_split(&one_para(&para), &words, 40);
        assert!(pieces.len() > 1);
        for p in &pieces {
            assert!(words(&p.text) <= 40, "{} words > 40", words(&p.text));
        }
        assert_eq!(joined(&pieces), para, "hard split must not lose or reorder text");
    }

    #[test]
    fn hard_split_never_cuts_inside_a_character() {
        // All multi-byte, so a naive byte cut would panic or corrupt.
        let para = "é→ü ".repeat(400);
        let pieces = hard_split(&one_para(&para), &words, 30);
        assert_eq!(joined(&pieces), para);
    }

    // ------------------------------------------------- index round-trip / prune

    /// The default model's index directory, which is where the semantic tests
    /// seed and assert.
    fn sem(v: &Path) -> PathBuf {
        semantic_dir(v, model_named(DEFAULT_MODEL).unwrap())
    }

    /// `load_index` narrates why it is rebuilding; no test asserts on that, so
    /// they all pass a journal that says nothing.
    fn loaded(dir: &Path, m: &Model) -> Option<LoadedIndex> {
        load_index(dir, m, &mut Journal::quiet())
    }

    fn unsplit(_: &str) -> usize {
        0
    }

    /// A measure for tests that are about parsing, not packing: nothing ever
    /// exceeds a budget, so a note comes back as the sections it has.
    const UNSPLIT: Budget = Budget { measure: &unsplit, prefix: Some("") };

    /// Words, for the tests that *are* about packing.
    const WORDS: Budget = Budget { measure: &words, prefix: Some("") };

    fn scratch(name: &str) -> PathBuf {
        // No tempfile dependency: a per-test directory under the system temp,
        // removed first so a previous failed run cannot leak into this one.
        let d = std::env::temp_dir().join(format!("org-semantic-test-{name}"));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// Write a note and return its vault-relative path, which is what the
    /// index stores.
    fn note(dir: &Path, name: &str) -> String {
        let body = format!(
            ":PROPERTIES:\n:ID: id-{name}\n:END:\n#+title: {name}\n\n* S\nText about {name}.\n"
        );
        let rel = format!("{name}.org");
        fs::write(dir.join(&rel), &body).unwrap();
        rel
    }

    /// Seed an index without embedding anything: vectors are zeros, which is
    /// all the reuse and prune paths inspect.  PATHS are vault-relative.
    fn seed(dir: &Path, paths: &[&str]) {
        let mut chunks = Vec::new();
        let mut files = std::collections::BTreeMap::new();
        for p in paths {
            chunks.push(Chunk {
                path: (*p).into(),
                id: None,
                heading: "H".into(),
                heading_line: 1,
                start_line: 1,
                end_line: 1,
                tags: Vec::new(),
                todo: None,
                priority: None,
                lang: "en-US".into(),
                hash: 0,
                text: "body".into(),
                embed_heading: None,
            });
            files.insert((*p).to_string(), content_hash(&fs::read(dir.join(p)).unwrap()));
        }
        let stamps =
            paths.iter().map(|p| ((*p).to_string(), stamp_of(&dir.join(p)).unwrap())).collect();
        let m = model_named(DEFAULT_MODEL).unwrap();
        let vectors = vec![0.0f32; chunks.len() * m.dim];
        save_index(
            &semantic_dir(dir, m),
            m,
            &Config::default(),
            0,
            &chunks,
            &vectors,
            files,
            stamps,
        )
        .unwrap();
    }

    /// Seed an index holding the chunks the vault really produces, so that the
    /// per-passage reuse has something it can recognise.  `seed` cannot serve
    /// here: its chunks are placeholders that no re-chunking would ever match,
    /// which is exactly what the reuse looks for.
    ///
    /// Vectors are distinct per chunk rather than zeroed, so a carried vector
    /// can be told from a freshly written one.
    fn seed_real(dir: &Path, paths: &[&str]) {
        let m = model_named(DEFAULT_MODEL).unwrap();
        let mut chunks = Vec::new();
        let mut files = std::collections::BTreeMap::new();
        for p in paths {
            let abs = dir.join(p);
            let text = fs::read_to_string(&abs).unwrap();
            chunks.extend(chunk_file(
                &abs,
                p,
                &text,
                None,
                &Config::default(),
                Target::Semantic,
                &UNSPLIT,
            ));
            files.insert((*p).to_string(), content_hash(text.as_bytes()));
        }
        let stamps =
            paths.iter().map(|p| ((*p).to_string(), stamp_of(&dir.join(p)).unwrap())).collect();
        let vectors: Vec<f32> =
            (0..chunks.len()).flat_map(|i| std::iter::repeat_n(i as f32 + 1.0, m.dim)).collect();
        save_index(
            &semantic_dir(dir, m),
            m,
            &Config::default(),
            0,
            &chunks,
            &vectors,
            files,
            stamps,
        )
        .unwrap();
    }

    /// A note whose bytes changed but whose passages did not: every vector is
    /// carried across and nothing is embedded.
    ///
    /// Regression on the write, not only on the saving: the early return used to
    /// ask whether anything needed embedding, and a note like this needs none —
    /// so its new hash was never recorded and it was read as changed on every
    /// later run, forever.
    #[test]
    fn a_changed_note_carries_over_the_passages_that_did_not_change() {
        let v = scratch("carry");
        let a = note(&v, "alpha");
        seed_real(&v, &[a.as_str()]);
        let m = model_named(DEFAULT_MODEL).unwrap();
        let before = fs::read(sem(&v).join("vectors.f32")).unwrap();
        let old_hash = loaded(&sem(&v), m).unwrap().files[&a];

        // Trailing blank lines: the file's bytes differ, its chunking does not.
        let abs = v.join(&a);
        let body = fs::read_to_string(&abs).unwrap();
        fs::write(&abs, format!("{body}\n\n")).unwrap();

        let r = cmd_index(
            &v,
            false,
            false,
            m,
            &Config::default(),
            &mut Journal::quiet(),
            None,
            &Cancel::default(),
        )
        .unwrap()
        .report;

        assert_eq!(r.embedded, 0, "no passage changed, so none may be embedded");
        assert!(r.carried > 0, "its passages must be carried over, not rebuilt");
        assert_eq!(
            fs::read(sem(&v).join("vectors.f32")).unwrap(),
            before,
            "carried vectors must be copied verbatim"
        );
        assert_ne!(
            loaded(&sem(&v), m).unwrap().files[&a],
            old_hash,
            "the new content hash must reach the manifest, or this repeats every run"
        );
    }

    /// The whole of the split, on the one path where it could silently
    /// half-work: an index written beside notes that are somewhere else.
    ///
    /// The failure it guards is not an error but an *empty answer* — notes
    /// looked for in the directory holding the index, none found, an index of
    /// nothing written, and every search then answering with nothing at all.
    #[test]
    fn a_vault_may_hold_only_its_index_and_say_where_the_notes_are() {
        let v = scratch("detached");
        let state = v.join("state");
        let notes = v.join("notes");
        fs::create_dir_all(state_dir(&state)).unwrap();
        fs::create_dir_all(&notes).unwrap();
        let rel = note(&notes, "pumps");
        fs::write(vault_file(&state), r#"{"version":1,"notes":"../notes"}"#).unwrap();

        // Relative to the vault, and normalised: `state/../notes` is not what a
        // message should print, nor what a client should be handed.
        assert_eq!(notes_root(&state).unwrap(), canonical(&notes).unwrap());

        let cfg = Config::default();
        let lang = LangConfig::default();
        let mut j = Journal::quiet();
        let report =
            cmd_index_lexical(&state, true, false, &lang, false, &cfg, &mut j, &Cancel::default())
                .unwrap();
        assert_eq!(report.files, 1, "the note was found where vault.json said");
        assert!(report.chunks > 0, "and it was indexed");

        // The index is in the vault, and nothing of it is beside the notes.
        assert!(lexical::stored_key(&state_dir(&state)).is_some());
        assert!(!state_dir(&notes).exists(), "nothing is written beside the notes");

        // A chunk's path is relative to the notes, which is what makes a
        // passage readable back and `dir:` predicates meaningful.
        let hits = {
            let stored = lexical::stored_key(&state_dir(&state)).unwrap();
            let analyzer = lexical::Analyzer::from_key(&stored).unwrap();
            let f = parse_query("pumps");
            lexical::search(&state_dir(&state), &f, 10, true, &analyzer).unwrap()
        };
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].1.path, rel);
        let mut cache = Notes::new();
        let text = passage(
            &notes,
            &hits[0].1.path,
            (hits[0].1.start_line, hits[0].1.end_line),
            &mut cache,
        );
        assert!(text.contains("pumps"), "read back from the notes, not from the vault: {text:?}");
    }

    /// The semantic half of the split, which no offline test can reach.
    ///
    /// `cmd_index` and `cmd_index_lexical` each resolve the notes root and hand
    /// it to `org_files`, `scan_vault` and `rel_path` — the same four lines twice,
    /// and the lexical copy is the one the fast tests cover.  Passing the vault
    /// where the notes belong would leave the semantic index of a detached vault
    /// **empty and successful**, which is why this is worth an embedding model:
    /// eyeballing "it is the same code" is what lets one of two copies rot.
    ///
    /// `--ignored`, and only with weights already cached: it must not quietly
    /// pull 133 MB.
    #[test]
    #[ignore]
    fn a_detached_vault_is_indexed_by_meaning_too() {
        let m = model_named(DEFAULT_MODEL).unwrap();
        if !weights_cached(m) {
            eprintln!("skipped: {} is not downloaded", m.name);
            return;
        }
        let v = scratch("detached-semantic");
        let state = v.join("state");
        let notes = v.join("notes");
        fs::create_dir_all(state_dir(&state)).unwrap();
        fs::create_dir_all(&notes).unwrap();
        let rel = note(&notes, "pumps");
        fs::write(vault_file(&state), r#"{"notes":"../notes"}"#).unwrap();

        let indexed = cmd_index(
            &state,
            true,
            false,
            m,
            &Config::default(),
            &mut Journal::quiet(),
            None,
            &Cancel::default(),
        )
        .unwrap();
        assert_eq!(indexed.report.files, 1, "the note was found where vault.json said");
        assert!(indexed.report.chunks > 0, "and embedded");

        // Written to the vault, nothing beside the notes, and addressed
        // relative to the notes — which is what makes the passage readable.
        let ix = Index::read(&semantic_dir(&state, m), m).unwrap();
        assert!(!state_dir(&notes).exists(), "nothing is written beside the notes");
        assert_eq!(ix.chunks[0].path, rel);
        let mut cache = Notes::new();
        let text = passage(
            &notes,
            &ix.chunks[0].path,
            (ix.chunks[0].start_line, ix.chunks[0].end_line),
            &mut cache,
        );
        assert!(text.contains("pumps"), "read back from the notes: {text:?}");
    }

    /// A real semantic index carries a language per chunk, and `lang:` narrows it.
    ///
    /// The third `--ignored` test that exists because the fast set cannot reach
    /// the code, not because it is slow, and for the same reason as the two
    /// above: `cmd_index` passing `None` where the lexical copy passes a `Lang`
    /// leaves every chunk labelled with the empty string, every `lang:` query
    /// answering with nothing, and the run reporting success.  A unit test on
    /// `chunk_file` cannot see that line, and it is the line the feature is.
    ///
    /// `--ignored`, and only with weights already cached: it must not quietly
    /// pull 133 MB.
    #[test]
    #[ignore]
    fn a_semantic_index_records_the_language_of_each_note() {
        let m = model_named(DEFAULT_MODEL).unwrap();
        if !weights_cached(m) {
            eprintln!("skipped: {} is not downloaded", m.name);
            return;
        }
        let v = scratch("semantic-langs");
        fs::create_dir_all(&v).unwrap();
        fs::write(
            v.join("de.org"),
            "#+title: Wörter\nDie Wörter der deutschen Sprache sind sehr lang und diese Notiz \
             ist ganz auf Deutsch geschrieben.\n",
        )
        .unwrap();
        fs::write(
            v.join("en.org"),
            "#+title: Atoms\nThe damped oscillations of a trapped atom, written in English \
             throughout this whole note.\n",
        )
        .unwrap();
        let cfg = Config { languages: vec!["en-US".into(), "de-DE".into()], ..Config::default() };
        let mut j = Journal::quiet();
        prepare_lang(&LangConfig { languages: cfg.languages.clone() }, &mut j).unwrap();
        cmd_index(&v, true, false, m, &cfg, &mut j, None, &Cancel::default()).unwrap();

        let ix = Index::read(&semantic_dir(&v, m), m).unwrap();
        let of = |p: &str| ix.chunks.iter().find(|c| c.path == p).map(|c| c.lang.clone());
        assert_eq!(of("de.org").as_deref(), Some("de-DE"), "labelled, not left empty");
        assert_eq!(of("en.org").as_deref(), Some("en-US"));

        // Which is the whole point: the predicate narrows the candidate list the
        // dot product runs over, in both directions.
        let narrowed = |q: &str| {
            let f = parse_query(q);
            ix.chunks.iter().filter(|c| f.matches(c)).map(|c| c.path.clone()).collect::<Vec<_>>()
        };
        assert_eq!(narrowed("lang:de Sprache"), vec!["de.org".to_string()]);
        assert_eq!(narrowed("-lang:de atoms"), vec!["en.org".to_string()]);
    }

    /// The old home is refused rather than read or ignored.
    ///
    /// It used to sit inside the state directory, which is a cache.  Ignoring
    /// one left there would make a detached vault look empty while the run
    /// reported success, and reading it as well would be a fallback nobody can
    /// see.
    #[test]
    fn a_pointer_left_in_the_cache_directory_is_refused_by_name() {
        let state = scratch("old-vault-place");
        let notes = state.parent().unwrap().join("old-vault-place-notes");
        fs::create_dir_all(&notes).unwrap();
        note(&notes, "alpha");

        // Where it belongs now, and it works.
        fs::write(vault_file(&state), r#"{"notes":"../old-vault-place-notes"}"#).unwrap();
        assert_eq!(notes_root(&state).unwrap(), canonical(&notes).unwrap());

        // And the old place is named, with where to put it.
        fs::create_dir_all(state_dir(&state)).unwrap();
        fs::write(state_dir(&state).join("vault.json"), r#"{"notes":"../elsewhere"}"#).unwrap();
        let e = notes_root(&state).unwrap_err().to_string();
        assert!(e.contains("no longer read"), "says it is not read: {e}");
        assert!(e.contains(VAULT_FILE), "and where it belongs: {e}");
    }

    /// Every way `vault.json` can be wrong, said rather than guessed at.
    ///
    /// Each of these would otherwise be a quiet empty index: a version this
    /// binary cannot read, a notes root that is not there, a misspelt key, and a
    /// pointer to a vault that points somewhere else again.
    #[test]
    fn a_vault_that_says_where_its_notes_are_is_read_strictly() {
        let v = scratch("vault-file");
        let state = v.join("state");
        let notes = v.join("notes");
        fs::create_dir_all(state_dir(&state)).unwrap();
        fs::create_dir_all(&notes).unwrap();
        let said = vault_file(&state);
        // `{:#}` and not `to_string()`: a serde failure arrives as the *cause*
        // under "reading <file>", which is what the CLI prints as `Caused by:`.
        let complaint = |json: &str| -> String {
            fs::write(&said, json).unwrap();
            format!("{:#}", notes_root(&state).unwrap_err())
        };

        // Nothing said at all, and nothing but a version: the notes are here.
        assert_eq!(notes_root(&state).unwrap(), state, "no file means no indirection");
        fs::write(&said, "{}").unwrap();
        assert_eq!(notes_root(&state).unwrap(), state, "an empty object is legal");
        fs::write(&said, r#"{"version":1}"#).unwrap();
        assert_eq!(notes_root(&state).unwrap(), state, "and says nothing about notes");

        let newer = complaint(r#"{"version":99}"#);
        assert!(newer.contains("version 99"), "{newer}");
        assert!(newer.contains(VAULT_FILE), "the file is named: {newer}");

        let missing = complaint(r#"{"notes":"nowhere"}"#);
        assert!(missing.contains("not a directory"), "{missing}");
        assert!(missing.contains(VAULT_FILE), "the file is named: {missing}");

        let typo = complaint(r#"{"note":"../notes"}"#);
        assert!(typo.contains("unknown field"), "a misspelt key is refused: {typo}");

        // One hop, not a chain.
        fs::create_dir_all(state_dir(&notes)).unwrap();
        fs::write(vault_file(&notes), r#"{"notes":"../state"}"#).unwrap();
        let chain = complaint(r#"{"notes":"../notes"}"#);
        assert!(chain.contains("one hop"), "{chain}");

        // But a `vault.json` at the notes root that says nothing about notes is
        // *allowed*, being where settings of the vault itself would be merged
        // from one day.  Refusing the file rather than the second indirection
        // would close that door.
        fs::write(vault_file(&notes), r#"{"version":1}"#).unwrap();
        fs::write(&said, r#"{"notes":"../notes"}"#).unwrap();
        assert_eq!(notes_root(&state).unwrap(), canonical(&notes).unwrap());
    }

    /// A vault with no notes at all is said, and notes left beside the index too.
    ///
    /// Both are silent otherwise, and both look like something else: an empty
    /// index reads as a broken search, and a note stranded in the placeholder
    /// reads as a chunking bug — it is there, it is never in a result, and no
    /// run mentions it.  The first is why `vault.json` living inside the
    /// disposable directory is safe enough: deleting it makes the notes look
    /// empty, and this is what says so.
    #[test]
    fn a_vault_with_nothing_to_index_says_so() {
        let v = scratch("nothing-to-index");
        let state = v.join("state");
        let notes = v.join("notes");
        fs::create_dir_all(state_dir(&state)).unwrap();
        fs::create_dir_all(&notes).unwrap();
        let cfg = Config::default();
        let lang = LangConfig::default();
        let run = |dir: &Path, j: &mut Journal| {
            cmd_index_lexical(dir, true, false, &lang, false, &cfg, j, &Cancel::default()).unwrap()
        };

        // An empty vault: the run works, and says what it found.
        let mut j = Journal::quiet();
        run(&state, &mut j);
        assert!(
            j.remarks.iter().any(|r| r.kind == "no-notes"),
            "an index of nothing is announced: {:?}",
            j.remarks
        );

        // Notes elsewhere, and one left behind in the placeholder.
        note(&notes, "pumps");
        note(&state, "stray");
        fs::write(vault_file(&state), r#"{"notes":"../notes"}"#).unwrap();
        let mut j = Journal::quiet();
        let report = run(&state, &mut j);
        assert_eq!(report.files, 1, "only the notes are indexed");
        let stranded = j.remarks.iter().find(|r| r.kind == "notes-elsewhere").expect("said");
        assert!(stranded.message.contains("not indexed"), "{}", stranded.message);

        // And no such remark when the notes are where the index is.
        let plain = scratch("nothing-to-index-plain");
        note(&plain, "pumps");
        let mut j = Journal::quiet();
        run(&plain, &mut j);
        assert!(
            !j.remarks.iter().any(|r| r.kind == "notes-elsewhere" || r.kind == "no-notes"),
            "an ordinary vault says neither: {:?}",
            j.remarks
        );
    }

    /// A stamp that moved without its note changing is written back — by both
    /// indexes, and by neither when there is nothing to write back.
    ///
    /// Two failures in one place, and both silent.  The lexical index returned
    /// before its manifest was written, so a `touch`ed or synced note was read
    /// and hashed again by every run from then on — the work a stamp exists to
    /// avoid — while the report cheerfully counted it as "restamped" each time.
    /// And the semantic index asked `by_hash > 0` instead of whether the stamps
    /// A rebuild reads every note, so the analyzer must be decided from all of
    /// them and not from the ones the scan happened to find stale.
    ///
    /// The two come apart exactly when the stored key cannot be read, which is a
    /// version bump: the scan then finds nothing stale, the analyzer is widened
    /// over an empty chunk list, and a trilingual vault comes back `langs=en`
    /// with its German and Italian notes stemmed as English. Nothing fails, and
    /// `lang:de` still answers, because the label is a stored field. So it bit
    /// on upgrade, on the vaults that most need stemming.
    #[test]
    fn a_rebuild_decides_the_analyzer_from_every_note() {
        let v = scratch("analyzer-rebuild");
        let cfg = Config::default();
        let lang = LangConfig::default();
        let lex = |full| {
            cmd_index_lexical(
                &v,
                full,
                false,
                &lang,
                false,
                &cfg,
                &mut Journal::quiet(),
                &Cancel::default(),
            )
            .unwrap()
        };
        // Prose in three languages, long enough for the classifier to be sure.
        fs::write(v.join("en.org"), "#+title: E\n* One\nThe turbo pump was baked out at 120 degrees for 48 hours before the chamber was vented.\n").unwrap();
        fs::write(v.join("de.org"), "#+title: D\n* Eins\nDie Woerter der deutschen Sprache sind oft sehr lang und zusammengesetzt, was das Lesen erschwert.\n").unwrap();
        fs::write(v.join("it.org"), "#+title: I\n* Uno\nLe parole della lingua italiana sono spesso melodiose e la pronuncia segue regole chiare.\n").unwrap();
        lex(true);

        let stored = || lexical::stored_key(&state_dir(&v)).unwrap();
        let all = stored();
        for l in ["de", "en", "it"] {
            assert!(all.contains(l), "a full build sees every language: {all}");
        }

        // What an upgrade leaves: a key this binary cannot parse, and not one
        // note changed since.
        let path = lex_manifest_path(&state_dir(&v));
        let mut m: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        m["key"] = serde_json::json!("v0 langs=en fold=false");
        fs::write(&path, serde_json::to_vec(&m).unwrap()).unwrap();

        lex(false);
        assert_eq!(stored(), all, "the rebuild reached the same analyzer as a full build");
    }

    /// differed, which under `--rehash` is every note: each rehash rewrote the
    /// whole index to store stamps identical to the ones already there.
    #[test]
    fn a_note_the_chunker_fails_on_is_skipped_named_and_tried_again() {
        let v = scratch("unparsable");
        let a = note(&v, "alpha");
        let b = note(&v, "beta");
        let cfg = Config::default();
        let lang = LangConfig::default();
        let lex = |full: bool| {
            let mut j = Journal::quiet();
            let r =
                cmd_index_lexical(&v, full, false, &lang, false, &cfg, &mut j, &Cancel::default())
                    .unwrap();
            (r, j.drain())
        };
        let recorded = || -> LexManifest {
            serde_json::from_slice(&fs::read(lex_manifest_path(&state_dir(&v))).unwrap()).unwrap()
        };
        let docs = || {
            let key = recorded().key;
            lexical::doc_count(&state_dir(&v), &lexical::Analyzer::from_key(&key).unwrap()).unwrap()
        };
        let plant = |p: Option<&str>| PLANTED_PANIC.with(|x| *x.borrow_mut() = p.map(Into::into));
        let named = |rs: &[Remark]| -> Vec<String> {
            rs.iter()
                .filter(|r| r.kind == "unparsable-file")
                .filter_map(|r| r.path.clone())
                .collect()
        };

        // A rebuild: the run goes on, names the note once, and records only the
        // note it indexed.
        plant(Some(&b));
        let (_, rs) = lex(true);
        assert_eq!(named(&rs), vec![b.clone()], "{rs:?}");
        assert!(recorded().files.contains_key(&a));
        assert!(!recorded().files.contains_key(&b) && !recorded().stamps.contains_key(&b));
        assert_eq!(docs(), 1);

        // The next run tries it again, since the manifest does not know it.
        plant(None);
        let (r, rs) = lex(false);
        assert!(named(&rs).is_empty(), "{rs:?}");
        assert_eq!(r.new, 1, "tried again as a new note");
        assert_eq!(docs(), 2);

        // An incremental run: the note changed and now fails.  Its old passages
        // go, or a search would answer from a version the manifest disowns.
        fs::write(v.join(&b), "* S\nText about beta, edited.\n").unwrap();
        plant(Some(&b));
        let (_, rs) = lex(false);
        plant(None);
        assert_eq!(named(&rs), vec![b.clone()], "{rs:?}");
        assert!(!recorded().files.contains_key(&b));
        assert_eq!(docs(), 1);
    }

    #[test]
    fn a_note_left_with_no_passages_leaves_the_word_index() {
        // `sync` deleted a note by the path of a new chunk.  A note edited down
        // to nothing has no new chunk, so its old passages stayed searchable.
        // The semantic index drops them.  A note that can no longer be read was
        // already dropped, and stays in the test so that it stays dropped.
        let v = scratch("no-passages");
        note(&v, "alpha");
        let b = note(&v, "beta");
        let c = note(&v, "gamma");
        let cfg = Config::default();
        let lang = LangConfig::default();
        let lex = |full: bool| {
            cmd_index_lexical(
                &v,
                full,
                false,
                &lang,
                false,
                &cfg,
                &mut Journal::quiet(),
                &Cancel::default(),
            )
            .unwrap()
        };
        let docs = || {
            let dir = state_dir(&v);
            let key = fs::read_to_string(dir.join("tantivy").join("analyzer.txt")).unwrap();
            lexical::doc_count(&dir, &lexical::Analyzer::from_key(key.trim()).unwrap()).unwrap()
        };
        lex(true);
        assert_eq!(docs(), 3);

        // Excluded by its tag.  A note with only a title still has a passage.
        fs::write(v.join(&b), "#+title: beta\n#+filetags: :noexport:\n").unwrap();
        fs::write(v.join(&c), b"* S\n\xff\xfe not UTF-8\n").unwrap();
        lex(false);
        assert_eq!(docs(), 1, "only alpha is left to find");
    }

    #[test]
    fn a_stamp_that_moved_without_its_note_is_written_back() {
        let v = scratch("restamp");
        let a = note(&v, "alpha");
        let cfg = Config::default();
        let lang = LangConfig::default();
        let m = model_named(DEFAULT_MODEL).unwrap();
        let lex = |full: bool, rehash: bool| {
            cmd_index_lexical(
                &v,
                full,
                rehash,
                &lang,
                false,
                &cfg,
                &mut Journal::quiet(),
                &Cancel::default(),
            )
            .unwrap()
        };
        let semantic = |rehash: bool| {
            cmd_index(&v, false, rehash, m, &cfg, &mut Journal::quiet(), None, &Cancel::default())
                .unwrap()
                .report
        };
        let recorded = || -> LexManifest {
            serde_json::from_slice(&fs::read(lex_manifest_path(&state_dir(&v))).unwrap()).unwrap()
        };

        lex(true, false);
        seed_real(&v, &[a.as_str()]);
        let was = recorded().stamps[&a];

        // The same bytes written again: the content is identical and the mtime
        // has moved, which is what `touch` and a sync leave behind.
        let abs = v.join(&a);
        let body = fs::read_to_string(&abs).unwrap();
        fs::write(&abs, &body).unwrap();
        let now = stamp_of(&abs).unwrap();
        assert_ne!(now, was, "the filesystem must have moved it, or this proves nothing");

        let r = lex(false, false);
        assert_eq!(recorded().stamps[&a], now, "the refreshed stamp must reach lexical.json");
        assert_eq!(r.chunks, 0, "and nothing needed indexing to get it there");
        assert!(!r.unchanged, "a run that wrote is not an unchanged one");
        assert!(!semantic(false).unchanged, "the semantic manifest is rewritten for it");
        assert_eq!(loaded(&sem(&v), m).unwrap().stamps[&a], now, "with the same stamp");

        // Nothing left to learn, so both may take the early return -- including
        // under `--rehash`, which trusts no stamp and hashes every note, and
        // must still not rewrite an index to store what is already stored.
        assert!(lex(false, false).unchanged);
        assert!(semantic(false).unchanged);
        assert!(lex(false, true).unchanged, "a rehash with nothing to correct writes nothing");
        assert!(semantic(true).unchanged, "and the same on the side that pays for it");
    }

    /// The saving that makes a large note cheap to edit: one new section costs
    /// one embedding, however many sections stand around it.
    #[test]
    fn adding_a_section_re_embeds_only_that_section() {
        let v = scratch("carry-one");
        let a = note(&v, "alpha");
        // A note of several sections, so there is something to carry.
        let abs = v.join(&a);
        let mut body = fs::read_to_string(&abs).unwrap();
        for i in 0..5 {
            body.push_str(&format!("\n* Section {i}\nA paragraph about topic {i}.\n"));
        }
        fs::write(&abs, &body).unwrap();
        seed_real(&v, &[a.as_str()]);
        let seeded = loaded(&sem(&v), model_named(DEFAULT_MODEL).unwrap()).unwrap().chunks.len();

        // Insert at the top: every line number below it moves, but a line is
        // metadata and no passage's text changed.
        fs::write(&abs, format!("* Section new\nSomething else entirely.\n{body}")).unwrap();

        // `chunk_file` rather than `cmd_index`, which would load the model to
        // embed the one new passage.
        let text = fs::read_to_string(&abs).unwrap();
        let fresh =
            chunk_file(&abs, &a, &text, None, &Config::default(), Target::Semantic, &UNSPLIT);
        let old = loaded(&sem(&v), model_named(DEFAULT_MODEL).unwrap()).unwrap();
        // Matched on the stored hash, as the indexer does — the old index no
        // longer carries the text to compare against.
        let cached: std::collections::HashMap<u64, usize> =
            old.chunks.iter().enumerate().map(|(i, c)| (c.hash, i)).collect();
        let missing = fresh.iter().filter(|c| !cached.contains_key(&c.hash)).count();

        assert_eq!(fresh.len(), seeded + 1, "the note gained exactly one passage");
        assert_eq!(missing, 1, "only the new passage may need embedding");
    }

    /// Regression: a run whose only change is a deleted note produced nothing to
    /// embed, hit the early return, and never wrote the pruned index — so the
    /// note stayed searchable until something unrelated changed.
    #[test]
    fn deleting_a_note_is_persisted_even_though_nothing_needs_embedding() {
        let v = scratch("prune");
        let a = note(&v, "alpha");
        let b = note(&v, "beta");
        seed(&v, &[a.as_str(), b.as_str()]);

        fs::remove_file(v.join(&b)).unwrap();
        cmd_index(
            &v,
            false,
            false,
            model_named(DEFAULT_MODEL).unwrap(),
            &Config::default(),
            &mut Journal::quiet(),
            None,
            &Cancel::default(),
        )
        .unwrap();

        let ix =
            loaded(&sem(&v), model_named(DEFAULT_MODEL).unwrap()).expect("index should still load");
        assert_eq!(ix.chunks.len(), 1, "beta's chunk must be gone");
        assert_eq!(ix.chunks[0].path, a);
        assert!(!ix.files.contains_key(&b), "beta must be gone from the manifest");
        assert_eq!(
            ix.vectors.len(),
            ix.chunks.len() * model_named(DEFAULT_MODEL).unwrap().dim,
            "halves stay aligned"
        );
    }

    // ----------------------------------------------------- the exclusion list

    /// The default group is `both`, a label may repeat, and each index reads the
    /// shared rules before its own.
    #[test]
    fn a_label_chooses_the_group_and_the_first_rules_belong_to_both() {
        let ex = Excludes::parse(
            "archive/\n\n[semantic]\ncode/\n\n[lexical]\ngen/\n\n[semantic]\nmore/\n",
        )
        .unwrap();
        let names = |t| ex.rules(t).map(|r| r.parts.join("/")).collect::<Vec<_>>();
        assert_eq!(names(Target::Semantic), ["archive", "code", "more"]);
        assert_eq!(names(Target::Lexical), ["archive", "gen"]);
    }

    /// Git's own tidying, and one thing it deliberately does not do: a trailing
    /// slash names a directory without anchoring the rule to the notes root.
    #[test]
    fn a_comment_a_blank_line_and_trailing_space_are_ignored() {
        let ex = Excludes::parse("# not a rule\n\n   \narchive/   \n").unwrap();
        assert_eq!(ex.both.len(), 1);
        assert_eq!(ex.both[0].parts, ["archive"]);
        assert!(ex.both[0].dir_only);
        assert!(!ex.both[0].anchored, "a trailing slash alone does not anchor");
    }

    /// Every refusal names its line. A rule that quietly does nothing looks
    /// exactly like a rule that worked, and there is no other check for it.
    #[test]
    fn a_bad_line_is_refused_and_the_message_says_which() {
        for (text, want) in [
            ("archive/\n[semanic]\n", "not a group label"),
            ("archive/\n!archive/keep.org\n", "un-excludes a path"),
            ("archive/\n[abc].org\n", "character class"),
            ("archive/\na\\b.org\n", "character class"),
            ("archive/\n/\n", "names no path"),
        ] {
            let said = format!("{:#}", Excludes::parse(text).expect_err(text));
            assert!(said.contains(want), "{said:?} should mention {want:?}");
            assert!(said.contains("line 2"), "{said:?} should name the line");
        }
    }

    /// The forms the manual documents, and what each one leaves alone.
    ///
    /// A path that does not end in `.org` stands for a directory here, which is
    /// what a vault looks like: every note carries the extension.
    #[test]
    fn each_pattern_form_matches_what_gitignore_would() {
        let cases: &[(&str, &[&str], &[&str])] = &[
            ("archive/", &["archive", "a/archive"], &["archive.org", "a/archive.org"]),
            (
                "inbox.org",
                &["inbox.org", "a/inbox.org", "a/b/inbox.org"],
                &["a/inbox", "inbox.org.bak"],
            ),
            ("/inbox.org", &["inbox.org"], &["a/inbox.org"]),
            ("journal/*/", &["journal/2019"], &["journal", "journal/2019/q1"]),
            (
                "journal/**",
                &["journal", "journal/2019", "journal/2019/x.org"],
                &["j/2019", "ajournal"],
            ),
            ("note?.org", &["note1.org", "a/noteB.org"], &["note.org", "note12.org"]),
        ];
        for (rule, hit, miss) in cases {
            let ex = Excludes::parse(&format!("{rule}\n")).unwrap();
            let r = &ex.both[0];
            for path in *hit {
                let parts: Vec<&str> = path.split('/').collect();
                assert!(
                    r.matches(&parts, !path.ends_with(".org")),
                    "`{rule}` should exclude `{path}`"
                );
            }
            for path in *miss {
                let parts: Vec<&str> = path.split('/').collect();
                assert!(
                    !r.matches(&parts, !path.ends_with(".org")),
                    "`{rule}` should leave `{path}` alone"
                );
            }
        }
    }

    /// The directory is skipped whole, not filtered note by note.
    ///
    /// `archive/` names a directory, so it cannot match a file. The note inside
    /// therefore matches no rule of its own, and its absence is the only proof
    /// that the walk never went in. Without that, a large archive is read on
    /// every run and nothing says so.
    #[test]
    fn an_excluded_directory_is_not_descended_into() {
        let v = scratch("exclude-walk");
        fs::create_dir_all(v.join("archive")).unwrap();
        note(&v, "alpha");
        note(&v.join("archive"), "keep");
        fs::write(v.join(IGNORE_FILE), "archive/\n").unwrap();

        let w = walk_notes(&v, Target::Semantic).unwrap();
        let seen: Vec<String> = w.files.iter().map(|f| rel_path(&w.notes, f)).collect();
        assert_eq!(seen, ["alpha.org"], "archive/keep.org matches no rule of its own");
    }

    /// A group narrows one index and leaves the other whole, which is the point
    /// of having three lists rather than one.
    #[test]
    fn a_group_narrows_one_index_and_leaves_the_other() {
        let v = scratch("exclude-groups");
        fs::create_dir_all(v.join("code")).unwrap();
        note(&v, "alpha");
        note(&v.join("code"), "helper");
        fs::write(v.join(IGNORE_FILE), "[semantic]\ncode/\n").unwrap();

        let walked = |t| {
            let w = walk_notes(&v, t).unwrap();
            let mut seen: Vec<String> = w.files.iter().map(|f| rel_path(&w.notes, f)).collect();
            seen.sort();
            seen
        };
        assert_eq!(walked(Target::Semantic), ["alpha.org"]);
        assert_eq!(walked(Target::Lexical), ["alpha.org", "code/helper.org"]);
    }

    /// Adding a rule costs no embedding.
    ///
    /// The note leaves the walk, `scan_vault` reports it as dropped by the same
    /// set difference a deletion goes through, and the index is written without
    /// it. No model is loaded, because nothing is stale: this test would need
    /// one if the note were re-read. It is the sibling of
    /// `deleting_a_note_is_persisted_even_though_nothing_needs_embedding`, which
    /// is the same path by another cause.
    #[test]
    fn an_excluded_note_leaves_the_index_without_embedding_anything() {
        let v = scratch("exclude-drop");
        let a = note(&v, "alpha");
        let b = note(&v, "beta");
        seed(&v, &[a.as_str(), b.as_str()]);

        fs::write(v.join(IGNORE_FILE), "beta.org\n").unwrap();
        cmd_index(
            &v,
            false,
            false,
            model_named(DEFAULT_MODEL).unwrap(),
            &Config::default(),
            &mut Journal::quiet(),
            None,
            &Cancel::default(),
        )
        .unwrap();

        let ix =
            loaded(&sem(&v), model_named(DEFAULT_MODEL).unwrap()).expect("index should still load");
        assert_eq!(ix.chunks.len(), 1, "beta's chunk must be gone");
        assert_eq!(ix.chunks[0].path, a);
        assert!(!ix.files.contains_key(&b), "beta must be gone from the manifest");
    }

    /// Zero means nothing was excluded, and that is load-bearing.
    ///
    /// A manifest written before the field existed reads as zero. If an empty
    /// list hashed to anything else, every index already on disk would report a
    /// change nobody made, on the first search after an upgrade.
    #[test]
    fn nothing_excluded_hashes_to_the_zero_an_older_manifest_reads() {
        let none = Excludes::default();
        assert_eq!(none.hash(Target::Semantic), 0);
        assert_eq!(none.hash(Target::Lexical), 0);

        let m: Manifest = serde_json::from_str(&format!(
            r#"{{"version":{INDEX_VERSION},"model":"bge-small-en","dim":384,"files":{{}}}}"#
        ))
        .unwrap();
        assert_eq!(m.exclude, 0, "an older manifest is silent, not different");
    }

    /// Two spellings of one rule hash alike, or reformatting the file would
    /// report a change nobody made. A trailing slash is not reformatting: it
    /// says the rule names a directory.
    #[test]
    fn one_rule_spelled_two_ways_hashes_the_same() {
        let hash = |text: &str| Excludes::parse(text).unwrap().hash(Target::Semantic);
        assert_eq!(hash("journal/2019/\n"), hash("/journal/2019/\n"));
        assert_ne!(hash("journal/2019/\n"), hash("journal/2019\n"));
    }

    /// A rule under one label moves that index's hash and leaves the other's,
    /// which is why the record cannot live in the file alone.
    #[test]
    fn a_group_moves_one_index_hash_and_leaves_the_other() {
        let ex = Excludes::parse("archive/\n[semantic]\ncode/\n").unwrap();
        let plain = Excludes::parse("archive/\n").unwrap();
        assert_eq!(ex.hash(Target::Lexical), plain.hash(Target::Lexical));
        assert_ne!(ex.hash(Target::Semantic), plain.hash(Target::Semantic));
    }

    /// A rule that matches nothing is still recorded.
    ///
    /// It moves no note, so every "did anything change" term stays empty and
    /// the run returned without writing. Every search then reported a stale
    /// list that no reindex could settle. Both indexes had it, and both are
    /// covered here, because the two early returns are separate code.
    ///
    /// Found by driving the tool rather than by a test: the run said it had
    /// nothing to do, and it was right about the notes.
    /// A private list wins outright, and nothing is merged.
    ///
    /// This is what lets somebody index a shared folder their own way.  A merge
    /// would make the effective list one that exists in neither file, and
    /// reading only the shared one would put their exclusions into the shared
    /// tree.
    #[test]
    fn a_private_exclusion_list_wins_over_the_shared_one() {
        let state = scratch("ignore-private");
        let notes = state.parent().unwrap().join("ignore-private-notes");
        fs::create_dir_all(&notes).unwrap();
        note(&notes, "alpha");
        note(&notes, "beta");
        fs::write(vault_file(&state), r#"{"notes":"../ignore-private-notes"}"#).unwrap();
        let root = notes_root(&state).unwrap();

        // Beside the notes, and it is used.
        fs::write(notes.join(IGNORE_FILE), "beta.org\n").unwrap();
        let shared = Excludes::read(&state, &root).unwrap();
        assert_eq!(shared.len(), 1);
        assert_eq!(
            walk_notes(&state, Target::Lexical).unwrap().files.len(),
            1,
            "beta is left out by the shared list"
        );

        // Beside the cache directory, and it replaces the other one whole.
        fs::write(state.join(IGNORE_FILE), "alpha.org\nno-such-note.org\n").unwrap();
        let private = Excludes::read(&state, &root).unwrap();
        assert_eq!(private.len(), 2, "both of its rules, and neither of the other file's");
        assert_ne!(
            private.hash(Target::Lexical),
            shared.hash(Target::Lexical),
            "the two lists are not the same list"
        );
        let walked = walk_notes(&state, Target::Lexical).unwrap();
        assert_eq!(walked.files.len(), 1, "one note is left out, not two");
        assert!(
            walked.files[0].ends_with("beta.org"),
            "and it is alpha that went, so nothing was merged: {:?}",
            walked.files
        );
    }

    #[test]
    fn a_rule_that_matches_nothing_is_still_recorded() {
        let v = scratch("exclude-norule");
        let a = note(&v, "alpha");
        let cfg = Config::default();
        let lang = LangConfig::default();
        let lex = |full| {
            cmd_index_lexical(
                &v,
                full,
                false,
                &lang,
                false,
                &cfg,
                &mut Journal::quiet(),
                &Cancel::default(),
            )
            .unwrap()
        };
        lex(true);
        seed(&v, &[a.as_str()]);

        fs::write(v.join(IGNORE_FILE), "no-such-note.org\n").unwrap();
        let want = |t| Excludes::read(&v, &v).unwrap().hash(t);
        assert_ne!(want(Target::Semantic), 0, "the rule is there to be recorded");

        cmd_index(
            &v,
            false,
            false,
            model_named(DEFAULT_MODEL).unwrap(),
            &cfg,
            &mut Journal::quiet(),
            None,
            &Cancel::default(),
        )
        .unwrap();
        lex(false);

        let semantic: Manifest =
            serde_json::from_slice(&fs::read(sem(&v).join("manifest.json")).unwrap()).unwrap();
        assert_eq!(semantic.exclude, want(Target::Semantic), "the semantic run recorded it");
        let lexical: LexManifest =
            serde_json::from_slice(&fs::read(lex_manifest_path(&state_dir(&v))).unwrap()).unwrap();
        assert_eq!(lexical.exclude, want(Target::Lexical), "and so did the lexical one");
    }

    #[test]
    fn an_unchanged_vault_is_left_alone() {
        let v = scratch("unchanged");
        let a = note(&v, "alpha");
        seed(&v, &[a.as_str()]);
        let before = fs::read(sem(&v).join("vectors.f32")).unwrap();
        cmd_index(
            &v,
            false,
            false,
            model_named(DEFAULT_MODEL).unwrap(),
            &Config::default(),
            &mut Journal::quiet(),
            None,
            &Cancel::default(),
        )
        .unwrap();
        assert_eq!(fs::read(sem(&v).join("vectors.f32")).unwrap(), before);
    }

    /// Regression: `cmd_search` embedded the query with a hardcoded BGE while the
    /// corpus had been embedded with another model.  Nothing failed — the
    /// vectors were simply near-orthogonal, so every score collapsed and the
    /// ranking was noise.  A model belongs to an index, and the manifest is
    /// where that is written down.
    #[test]
    fn an_index_belongs_to_the_model_that_built_it() {
        let v = scratch("model-identity");
        let a = note(&v, "alpha");
        seed(&v, &[a.as_str()]);

        let manifest: Manifest =
            serde_json::from_slice(&fs::read(sem(&v).join("manifest.json")).unwrap()).unwrap();
        assert_eq!(manifest.model, DEFAULT_MODEL, "the index records its model");
        assert!(model_named(&manifest.model).is_ok(), "and search can resolve it back");

        // Asked for under a different model, the index must be refused rather
        // than read: its vectors answer a different question.
        let other = model_named("e5-large").unwrap();
        assert_ne!(other.dim, model_named(DEFAULT_MODEL).unwrap().dim);
        assert!(loaded(&state_dir(&v), other).is_none());
    }

    #[test]
    fn an_excluded_subtree_takes_its_children_with_it() {
        let text = "#+title: T\n* Public\nordinary prose here\n\
                    * Private :noexport:\nsecret prose here\n\
                    ** Deeper\nstill under the excluded parent\n";
        let c = chunk_file(
            Path::new("/v/n.org"),
            "n.org",
            text,
            None,
            &Config::default(),
            Target::Semantic,
            &UNSPLIT,
        );
        let texts: Vec<&str> = c.iter().map(|x| x.text.as_str()).collect();
        assert_eq!(texts.len(), 1, "only the public section survives: {texts:?}");
        assert!(texts[0].contains("ordinary"));

        // The exclusion is inherited, so it is the child that proves it works:
        // a per-heading rule would have kept "Deeper".
        let keep = Config { exclude_tagged: vec![], ..Config::default() };
        let all = chunk_file(
            Path::new("/v/n.org"),
            "n.org",
            text,
            None,
            &keep,
            Target::Semantic,
            &UNSPLIT,
        );
        assert_eq!(all.len(), 3, "and nothing is dropped when nothing is excluded");
    }

    #[test]
    fn a_block_body_is_embedded_or_labelled_by_policy() {
        let text = "#+title: T\n* S\nbefore the snippet\n\n\
                    #+begin_src bash\nrm -rf /tmp/x\n#+end_src\n\n\
                    after the snippet\n";
        let cfg = Config::default();
        let sem = chunk_file(
            Path::new("/v/n.org"),
            "n.org",
            text,
            None,
            &cfg,
            Target::Semantic,
            &UNSPLIT,
        );
        let lex =
            chunk_file(Path::new("/v/n.org"), "n.org", text, None, &cfg, Target::Lexical, &UNSPLIT);

        // The body is not embedded, but the seam and the fact survive: without
        // the placeholder the two paragraphs would read as adjacent.
        assert!(!sem[0].text.contains("rm -rf"), "code is not embedded: {:?}", sem[0].text);
        assert!(sem[0].text.contains("[src bash]"), "labelled: {:?}", sem[0].text);
        assert!(sem[0].text.contains("before") && sem[0].text.contains("after"));

        // Exact match is what lexical is for, so the body stays whole there.
        assert!(lex[0].text.contains("rm -rf /tmp/x"), "{:?}", lex[0].text);
        assert!(!lex[0].text.contains("[src"), "no label in an exact-match index");
    }

    #[test]
    fn results_go_but_quotations_stay() {
        let text = "#+title: T\n* S\nprose\n\n#+RESULTS:\n: mounted ok\n: 0 errors\n\n\
                    #+begin_quote\nA quotation is prose set off.\n#+end_quote\n";
        let cfg = Config::default();
        let sem = chunk_file(
            Path::new("/v/n.org"),
            "n.org",
            text,
            None,
            &cfg,
            Target::Semantic,
            &UNSPLIT,
        );
        // Babel output is generated and nobody looks for it by meaning; a
        // quotation is prose someone chose to set off.
        assert!(!sem[0].text.contains("mounted ok"), "{:?}", sem[0].text);
        assert!(sem[0].text.contains("quotation is prose"), "{:?}", sem[0].text);

        let lex =
            chunk_file(Path::new("/v/n.org"), "n.org", text, None, &cfg, Target::Lexical, &UNSPLIT);
        assert!(lex[0].text.contains("mounted ok"), "still findable by word");
    }

    /// The example is the first thing a user edits, so it must parse — and it
    /// must be the defaults, or it silently changes their index the moment they
    /// pass it.  `include_str!` means a stale example fails the build, not a
    /// user's run.
    /// README.md is the GitHub landing page; `docs/manual.org` is the manual the
    /// site is built from. They share a tagline and the worked example, and
    /// those drifted apart once already — so they are compared here rather than
    /// remembered.
    #[test]
    fn the_landing_page_agrees_with_the_manual() {
        let md = include_str!("../README.md");
        let org = include_str!("../docs/manual.org");
        let strip = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");

        let tagline = "org-semantic brings embedding search to org-mode.";
        assert!(md.contains(tagline) && org.contains(tagline), "the tagline moved");

        // The demo is the part carrying real numbers, so it rots fastest.
        let block = |s: &str, open: &str| {
            let start = s.find(open).expect("no console block") + open.len();
            strip(&s[start..][..s[start..].find("```").or(s[start..].find("#+end_src")).unwrap()])
        };
        assert_eq!(
            block(md, "```console\n"),
            block(org, "#+begin_src console\n"),
            "the worked example differs between the two READMEs"
        );
    }

    /// Every anchor either document links to exists, and no top-level section
    /// of the manual is missing from the landing page's contents.
    ///
    /// Renaming a heading is safe and renaming its `:CUSTOM_ID:` is not: the
    /// published anchor comes from the ID, so a link keeps pointing at a
    /// heading that no longer answers to it. That happened -- `Status` became
    /// `Future developments`, the ID moved with it, and `README.md` went on
    /// linking to `#status`, which lands the reader at the top of the page with
    /// nothing to say why. A dead in-page anchor raises no error anywhere.
    ///
    /// The contents are checked at the **top level only**. Below that they are
    /// hand-picked -- six subsections are deliberately absent -- so a
    /// completeness rule there would be a rule nobody agreed to. A whole
    /// top-level section missing is different: the contents are the only index
    /// the site has, so the section is unreachable.
    #[test]
    fn every_anchor_resolves_and_every_section_is_in_the_contents() {
        let org = include_str!("../docs/manual.org");
        let md = include_str!("../README.md");

        // `:CUSTOM_ID: x` -- the published anchor for the heading above it.
        let ids: Vec<&str> = org
            .lines()
            .filter_map(|l| l.trim().strip_prefix(":CUSTOM_ID:"))
            .map(str::trim)
            .collect();
        assert!(ids.len() > 20, "the IDs must have been found at all: {}", ids.len());

        // Every `[[#x]` in the manual, and every `.../#x` in the README.
        let inside = org.split("[[#").skip(1).filter_map(|r| r.split_once(']').map(|(a, _)| a));
        let landing = md
            .split("alberti42.github.io/org-semantic/#")
            .skip(1)
            .filter_map(|r| r.split_once(')').map(|(a, _)| a));
        let mut linked: Vec<&str> = Vec::new();
        for (from, anchors) in [
            ("the manual", Box::new(inside) as Box<dyn Iterator<Item = _>>),
            ("README.md", Box::new(landing)),
        ] {
            for a in anchors {
                assert!(ids.contains(&a), "{from} links to #{a}, which no heading answers to");
                linked.push(a);
            }
        }

        // Every `* Heading` takes the next `:CUSTOM_ID:` under it. `** X` does
        // not match, since the prefix tested is an asterisk and a space.
        let mut top: Vec<&str> = Vec::new();
        let mut lines = org.lines();
        while let Some(l) = lines.next() {
            if !l.starts_with("* ") {
                continue;
            }
            let id = lines
                .by_ref()
                .take(5)
                .find_map(|n| n.trim().strip_prefix(":CUSTOM_ID:"))
                .map(str::trim)
                .unwrap_or_else(|| panic!("`{l}` has no :CUSTOM_ID:, so nothing can link to it"));
            top.push(id);
        }
        assert!(top.len() > 5, "the sections must have been found at all: {top:?}");
        for id in &top {
            // `what-it-does` is the one exception: the README reproduces that
            // list, so a link would send the reader from it to itself.
            if *id == "what-it-does" {
                continue;
            }
            assert!(
                linked.contains(id),
                "the manual has a top-level `{id}` that the README contents do not list"
            );
        }
    }

    /// Every method the server answers is in the manual's table, and no method
    /// is listed that it does not answer.
    ///
    /// Both directions are quiet. A method the table omits is one a client
    /// author never learns exists -- `doctor` and `download` were both absent,
    /// one of them for a whole release. A method the table names and the server
    /// does not answer sends that author to write a call that comes back
    /// "unknown method".
    ///
    /// The names are read out of the dispatch itself, so adding an arm to it is
    /// what fails this rather than remembering to.
    #[test]
    fn every_method_is_in_the_manual() {
        let org = include_str!("../docs/manual.org");
        let serve = include_str!("serve.rs");

        // The dispatch arms: `"name" => server.something(...)`. Mode strings
        // (`"both"`, `"lexical"`) are matched to a tuple and so do not appear.
        let mut answered: Vec<&str> = serve
            .lines()
            .filter_map(|l| l.trim().strip_prefix('"'))
            .filter_map(|r| r.split_once("\" =>"))
            .filter(|(_, tail)| tail.contains("server.") || tail.contains("break"))
            .map(|(name, _)| name)
            .collect();
        // Answered on the loop rather than in that match, and part of the
        // protocol either way.
        answered.extend(["initialize", "initialized", "shutdown", "reload"]);
        answered.sort_unstable();
        answered.dedup();
        assert!(answered.len() > 8, "the dispatch must have been read: {answered:?}");

        // Only the rows of the table under `Methods:`. Scoped to that one
        // table because several others in the manual also open their first
        // column with `=name=`, and comparing against all of them would make
        // the second direction below meaningless.
        let table = org.split("\nMethods:\n").nth(1).expect("the manual has no Methods: table");
        let listed: Vec<&str> = table
            .lines()
            .skip_while(|l| !l.starts_with('|'))
            .take_while(|l| l.starts_with('|'))
            .filter_map(|l| l.trim().strip_prefix("| ="))
            .filter_map(|r| r.split_once('=').map(|(name, _)| name))
            .collect();
        assert!(listed.len() > 8, "the table must have been read: {listed:?}");

        for m in &answered {
            // `initialized` is the notification that finishes the handshake and
            // returns nothing, so the table covers it under `initialize`.
            if *m == "initialized" {
                continue;
            }
            assert!(listed.contains(m), "the server answers `{m}` and the manual does not list it");
        }
        for m in &listed {
            assert!(
                answered.contains(m),
                "the manual lists `{m}` and the server does not answer it"
            );
        }
    }

    /// Every warning kind is named in the manual, and no kind is named that has
    /// gone.
    ///
    /// Found by a reader, not by a test: the table still listed a warning about
    /// a cached policy months after the cache was removed, and had never listed
    /// the two that say a vault has no notes.  Both directions are quiet -- a
    /// client author reads the table and writes a branch for a kind that never
    /// arrives, or meets one the table does not mention.
    #[test]
    fn every_warning_kind_is_in_the_manual() {
        let src = format!("{}{}", include_str!("main.rs"), include_str!("serve.rs"));
        // Every one is built the same way, which is what makes this checkable.
        let mut kinds: Vec<&str> = src
            .match_indices("Remark::new(")
            .filter_map(|(i, _)| {
                let rest = &src[i + "Remark::new(".len()..];
                let rest = rest.trim_start();
                let rest = rest.strip_prefix('"')?;
                rest.split('"').next()
            })
            .filter(|k| !k.is_empty() && k.chars().all(|c| c.is_ascii_lowercase() || c == '-'))
            .collect();
        kinds.sort_unstable();
        kinds.dedup();
        assert!(kinds.len() > 5, "the kinds are found at all: {kinds:?}");

        let manual = include_str!("../docs/manual.org");
        let table = manual
            .split_once("| =kind=                        | what it tells you")
            .expect("the warnings table")
            .1
            .split_once("\n\n")
            .expect("its end")
            .0;
        for kind in &kinds {
            assert!(table.contains(&format!("={kind}=")), "{kind} is not in the table");
        }
        // And nothing in the table has gone.
        for row in table.lines().filter(|l| l.starts_with("| =")) {
            let named = row.trim_start_matches("| =").split('=').next().unwrap();
            assert!(kinds.contains(&named), "the table names {named}, which nothing raises");
        }
    }

    /// Every labelled failure is named in the manual.
    ///
    /// The same drift as the warnings table, and it had happened here too: two
    /// kinds a client meets often — a model that is not downloaded, and one
    /// already being fetched — were in no table at all. A client author reads
    /// that table to decide what to branch on.
    ///
    /// Named *somewhere* in the manual rather than in one table, since
    /// `cancelled` is documented where cancelling is explained.
    #[test]
    fn every_labelled_failure_is_in_the_manual() {
        let src = format!("{}{}", include_str!("main.rs"), include_str!("serve.rs"));
        let mut kinds: Vec<&str> = src
            .match_indices("fault(")
            .filter_map(|(i, _)| {
                let rest = &src[i + "fault(".len()..].trim_start();
                rest.strip_prefix('"')?.split('"').next()
            })
            .filter(|k| !k.is_empty() && k.chars().all(|c| c.is_ascii_lowercase() || c == '-'))
            // The fixture in `a_label_does_not_disturb_the_message_it_labels`.
            .filter(|k| *k != "test-kind")
            .collect();
        kinds.sort_unstable();
        kinds.dedup();
        assert!(kinds.len() > 5, "the kinds are found at all: {kinds:?}");

        let manual = include_str!("../docs/manual.org");
        for kind in &kinds {
            assert!(manual.contains(&format!("={kind}=")), "{kind} is not in the manual");
        }
    }

    /// `USAGE` is copied into the manual.  Nobody diffs that copy by hand, so it
    /// goes stale: adding `--version` left the manual describing a tool that had
    /// none.
    #[test]
    fn both_documents_quote_the_usage_the_binary_prints() {
        let org = include_str!("../docs/manual.org");
        let start = org.find("usage: org-semantic").expect("the manual quotes it");
        let end = start + org[start..].find("#+end_example").expect("inside an example block");
        let quoted = org[start..end].trim_end();
        assert_eq!(
            quoted.split_whitespace().collect::<Vec<_>>(),
            USAGE.split_whitespace().collect::<Vec<_>>(),
            "docs/manual.org quotes a usage block the binary no longer prints"
        );
    }

    #[test]
    fn the_example_config_is_exactly_the_defaults() {
        let text = include_str!("../config.example.json");
        let cfg: Config = serde_json::from_str(text).expect("config.example.json must parse");
        assert_eq!(cfg, Config::default());
    }

    /// A scratch name is a lock on a directory.  Two tests must not share one.
    ///
    /// `scratch` starts with `remove_dir_all`.  If two tests share a name, the
    /// one that starts second deletes the other's vault while it runs.  The panic
    /// then occurs where that test next uses the directory, which is far from the
    /// cause.  Two tests did share `restamp`, and the failure looked twice like a
    /// flake.
    ///
    /// This test reads its own source, because there is no other way to check it.
    /// Build the word index of a vault, which needs no embedding model.
    fn lexical_index(v: &Path) {
        let cfg = Config::default();
        let lang = LangConfig::default();
        cmd_index_lexical(
            v,
            true,
            false,
            &lang,
            false,
            &cfg,
            &mut Journal::quiet(),
            &Cancel::default(),
        )
        .unwrap();
    }

    /// A broken configuration file is named, with its reason, and nothing
    /// about the vault is claimed that could not be worked out.
    ///
    /// This is the whole point of the command: the same mistake used to be
    /// reported as `0 exclusion rules`, which reads as a healthy vault.
    #[test]
    fn the_doctor_names_a_file_it_cannot_read() {
        let v = scratch("doctor-broken");
        note(&v, "alpha");
        fs::write(v.join(IGNORE_FILE), "[semnatic]\ncode/\n").unwrap();
        let r = doctor::Report::on(&v);
        assert!(!r.healthy(), "a file that will not read is a problem");
        let said = doctor::rendered(&r);
        assert!(said.contains("line 1"), "the line is named: {said}");
        assert!(said.contains("is not a group label"), "and the reason: {said}");
        assert!(said.contains("will not read"), "and the file is listed as unread: {said}");
        // The count is not guessed at, which is what `status` used to do.
        assert!(!said.contains("0 rules"), "no count is invented: {said}");
    }

    /// A vault nothing is wrong with says so, and says what it has.
    #[test]
    fn the_doctor_reports_a_healthy_vault_as_healthy() {
        let v = scratch("doctor-healthy");
        note(&v, "alpha");
        fs::write(v.join(IGNORE_FILE), "archive/\n").unwrap();
        lexical_index(&v);
        let r = doctor::Report::on(&v);
        let said = doctor::rendered(&r);
        assert!(r.healthy(), "nothing is wrong with it: {said}");
        assert!(said.contains("Nothing to report"), "and it says so: {said}");
        assert!(said.contains("1 rule"), "the rules are counted: {said}");
        assert!(said.contains("1 .org file"), "and the notes are: {said}");
    }

    /// An index behind the exclusion list is reported, and the remedy is the
    /// cheap one: a plain incremental run, never `--full`.
    #[test]
    fn the_doctor_reports_an_index_behind_the_exclusion_list() {
        let v = scratch("doctor-drift");
        note(&v, "alpha");
        note(&v, "beta");
        lexical_index(&v);
        assert!(doctor::Report::on(&v).healthy(), "built under the list it now holds");
        fs::write(v.join(IGNORE_FILE), "beta.org\n").unwrap();
        let said = doctor::rendered(&doctor::Report::on(&v));
        assert!(said.contains("different exclusion list"), "it is behind: {said}");
        assert!(said.contains("--both"), "and the remedy is an incremental run: {said}");
        assert!(!said.contains("--full"), "which is not a rebuild: {said}");
    }

    /// A vault whose notes cannot be located still reports, because that is
    /// exactly when somebody asks.
    #[test]
    fn the_doctor_reports_on_a_vault_it_cannot_resolve() {
        let v = scratch("doctor-nowhere");
        fs::write(v.join(VAULT_FILE), r#"{"notes":"/no/such/place"}"#).unwrap();
        let r = doctor::Report::on(&v);
        assert!(!r.healthy());
        let said = doctor::rendered(&r);
        assert!(said.contains("Downloads"), "the rest of the report still answers: {said}");
        assert!(said.contains("not known"), "and the notes are not claimed: {said}");
    }

    #[test]
    fn no_two_tests_share_a_scratch_directory() {
        let src = include_str!("main.rs");
        let mut names: Vec<&str> = src
            .split("scratch(\"")
            .skip(1)
            .filter_map(|rest| rest.split_once('"').map(|(name, _)| name))
            .collect();
        assert!(names.len() > 20, "the call sites must have been found at all: {names:?}");
        names.sort_unstable();
        let before = names.len();
        names.dedup();
        assert_eq!(before, names.len(), "two tests share a scratch directory and will race");
    }

    #[test]
    fn a_policy_is_compared_by_meaning_not_by_bytes() {
        let a: Config =
            serde_json::from_str(r#"{"exclude_tagged":["noexport","ARCHIVE"]}"#).unwrap();
        let b: Config =
            serde_json::from_str(r#"{"exclude_tagged":["ARCHIVE","noexport","ARCHIVE"]}"#).unwrap();
        for t in [Target::Semantic, Target::Lexical] {
            assert_eq!(a.hash_for(t), b.hash_for(t), "order and duplicates are not changes");
            assert_eq!(a.hash_for(t), Config::default().hash_for(t), "restating defaults is free");
            assert_ne!(
                a.hash_for(t),
                Config { exclude_tagged: vec![], ..Config::default() }.hash_for(t),
                "a real change is seen"
            );
        }

        // A typo must not be a setting that silently does nothing.
        assert!(serde_json::from_str::<Config>(r#"{"exclude_tag":["x"]}"#).is_err());
    }

    /// A note that cannot be read is missing from the index, and silence about
    /// that is the difference between "no results" and "no results *yet*".
    #[test]
    fn a_note_that_cannot_be_read_is_reported_against_its_vault_relative_path() {
        let v = scratch("unreadable");
        note(&v, "fine");
        // Not UTF-8, which is what `read_to_string` refuses.
        fs::write(v.join("broken.org"), [0xffu8, 0xfe, 0x00]).unwrap();
        let mut files = Vec::new();
        org_files(&v, &v, &[], &mut files).unwrap();
        files.sort();

        let scan = scan_vault(
            &v,
            &files,
            None,
            false,
            "lexical",
            &mut Journal::quiet(),
            &Cancel::default(),
        )
        .unwrap();
        let mut j = Journal::quiet();
        report_unreadable(&scan, &mut j);
        let rs = j.drain();
        assert_eq!(rs.len(), 1, "one unreadable note, one remark: {rs:?}");
        assert_eq!(rs[0].kind, "unreadable-file");
        // Vault-relative, the way a hit is addressed — not the absolute path
        // that happened to be on hand.
        assert_eq!(rs[0].path.as_deref(), Some("broken.org"));
        assert!(scan.stale.iter().any(|s| s.path == "fine.org"), "the rest is still scanned");
    }

    /// The bar and the notification are one event rendered twice, so a hook
    /// hears exactly what the terminal is shown — no more, no fewer.
    #[test]
    fn what_the_terminal_draws_is_what_a_watcher_hears() {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut j = Journal::quiet();
        let sink = seen.clone();
        j.watch = Some(Box::new(move |p| sink.lock().unwrap().push((p.phase, p.done, p.last))));
        for i in 0..3 {
            j.progress(&Progress::new("semantic", "embed", "chunks", i, 0.1).of(3));
        }
        j.progress(&Progress::new("semantic", "embed", "chunks", 3, 0.1).of(3).last());
        assert_eq!(
            *seen.lock().unwrap(),
            [("embed", 0, false), ("embed", 1, false), ("embed", 2, false), ("embed", 3, true)]
        );
    }

    /// `printed()` reads the fields that are there rather than switching on the
    /// phase, which is what keeps it from having to learn the phases.
    #[test]
    fn a_bar_shows_a_rate_only_where_there_is_something_to_rate() {
        let counted = Progress::new("semantic", "embed", "chunks", 64, 2.0).of(128);
        assert!(counted.printed().contains("64/128 chunks"));
        assert!(!counted.printed().contains("tok/s"), "no tokens given, no token rate");

        let with_tokens = counted.tokens(1000, 4000);
        assert!(with_tokens.printed().contains("tok/s"));
        assert!(with_tokens.printed().contains("eta"));

        // A download has a size but no denominator, so it must not render as a
        // bar sitting at zero — that reads as a hang.
        let fetching =
            Progress::new("semantic", "download", "bytes", 0, 0.0).maybe_sized(Some(470_000_000));
        let s = fetching.printed();
        assert!(s.contains("470 MB"), "says how big: {s}");
        assert!(!s.contains('/'), "and shows no fraction: {s}");
    }

    /// Every size this quotes is one someone is about to wait for, so rounding
    /// it to nothing is worse than not saying it.  The 917 kB classifier read
    /// as "0 MB" until this existed.
    #[test]
    fn a_size_is_quoted_in_a_unit_that_survives_rounding() {
        assert_eq!(human_bytes(938_013), "938 kB");
        assert_eq!(human_bytes(133_093_490), "133 MB");
        assert_eq!(human_bytes(2_235_909_179), "2.2 GB");
        // Not knowing is a supported answer, and must not read as knowing zero.
        assert!(!fetching_now("a model", None, "").contains('('));
        assert!(fetching_now("a model", Some(133_093_490), "").contains("133 MB"));
    }

    /// A quoted size says what it covers, because for one of the two callers it
    /// is not the whole download.
    ///
    /// The classifier is a single file, so its size is all of it.  An embedding
    /// model is weights plus a tokenizer and three configs that `download_size`
    /// cannot see — 0.7 MB of tokenizer under BGE's WordPiece, 17 MB under E5's
    /// 250,002-token unigram vocabulary.  Quoting the weights alone as the total
    /// is short by a quarter of a minute's download on a slow line.
    #[test]
    fn a_quoted_size_says_what_it_leaves_out() {
        let model = fetching_now("e5-small", Some(470_268_510), " of weights, plus its tokenizer");
        assert!(model.contains("470 MB of weights, plus its tokenizer"), "{model}");
        // And the classifier says no such thing, having no tokenizer at all.
        let classifier = fetching_now("the language classifier", Some(938_013), "");
        assert!(classifier.contains("(938 kB)"), "{classifier}");
        assert!(!classifier.contains("tokenizer"), "{classifier}");
    }

    /// One report as a test cares about it.
    #[derive(Debug, PartialEq)]
    struct Seen {
        target: &'static str,
        phase: &'static str,
        done: usize,
        total: Option<usize>,
        last: bool,
    }

    /// A journal that keeps every report a run made, for asserting on what it
    /// announced rather than on what it returned.
    fn watched() -> (Journal, std::sync::Arc<std::sync::Mutex<Vec<Seen>>>) {
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut j = Journal::quiet();
        let sink = log.clone();
        j.watch = Some(Box::new(move |p| {
            sink.lock().unwrap().push(Seen {
                target: p.target,
                phase: p.phase,
                done: p.done,
                total: p.total,
                last: p.last,
            })
        }));
        (j, log)
    }

    /// The phase order a client renders, and the guarantee it renders against:
    /// every phase ends at its total, exactly once.
    #[test]
    fn a_lexical_index_announces_each_phase_and_finishes_it() {
        let v = scratch("progress-lexical");
        for n in ["a", "b", "c"] {
            note(&v, n);
        }
        let (mut j, log) = watched();
        cmd_index_lexical(
            &v,
            true,
            false,
            &LangConfig::default(),
            false,
            &Config::default(),
            &mut j,
            &Cancel::default(),
        )
        .unwrap();

        let seen = lock(&log);
        let order: Vec<&str> = seen.iter().map(|s| s.phase).fold(Vec::new(), |mut a, p| {
            if a.last() != Some(&p) {
                a.push(p);
            }
            a
        });
        assert_eq!(order, ["scan", "chunk"], "in the order the work happens");
        assert!(seen.iter().all(|s| s.target == "lexical"), "each says which index it is");
        // A warm cache must not announce a download it is not doing.
        assert!(!seen.iter().any(|s| s.phase == "download"));

        for phase in ["scan", "chunk"] {
            let ends: Vec<&Seen> = seen.iter().filter(|s| s.phase == phase && s.last).collect();
            assert_eq!(ends.len(), 1, "{phase} ends once: {seen:?}");
            assert_eq!(ends[0].done, 3, "{phase} counted every note");
            assert_eq!(ends[0].total, Some(3));
        }
    }

    /// The bug this was written against: both chunking loops and the scan leave
    /// the body early for a note that did not change, so a counter bumped at the
    /// *bottom* under-reports by exactly the notes an incremental run skips —
    /// which is nearly all of them, on the runs where scanning is the whole of
    /// the wait.  A client would watch the count stall short of the total and
    /// never see it close.
    #[test]
    fn a_run_that_skips_every_note_still_counts_them_all() {
        let v = scratch("progress-skips");
        let notes: Vec<String> = ["alpha", "beta", "gamma"].iter().map(|n| note(&v, n)).collect();
        seed_real(&v, &notes.iter().map(String::as_str).collect::<Vec<_>>());

        let (mut j, log) = watched();
        let m = model_named(DEFAULT_MODEL).unwrap();
        // Nothing changed since the seed, so every file takes an early exit.
        let r =
            cmd_index(&v, false, false, m, &Config::default(), &mut j, None, &Cancel::default())
                .unwrap()
                .report;
        assert_eq!(r.embedded, 0, "the premise: this run does no work per note");

        let seen = lock(&log);
        for phase in ["scan", "chunk"] {
            let run: Vec<&Seen> = seen.iter().filter(|s| s.phase == phase).collect();
            // Asserting only on the closing report would prove nothing: it is
            // emitted after the loop and says `done == total` however little the
            // loop counted.  What the bug destroys is the *progression* — with
            // the counter at the bottom, a run that skips every note reports
            // once, at the end, having appeared frozen throughout.
            let counted: Vec<usize> = run.iter().filter(|s| !s.last).map(|s| s.done).collect();
            assert_eq!(
                counted,
                (0..3).collect::<Vec<_>>(),
                "{phase} must report on every note it visits, skipped or not: {seen:?}"
            );
            let ends: Vec<&&Seen> = run.iter().filter(|s| s.last).collect();
            assert_eq!(ends.len(), 1, "{phase} ends once");
            assert_eq!((ends[0].done, ends[0].total), (3, Some(3)));
        }
    }

    /// The lexical indexer chunks once to find out whether the analyzer widened,
    /// then throws that away and chunks everything again if it did.  The
    /// discarded pass must not report: a client would see the count reach the
    /// total, then start over.
    #[test]
    fn the_speculative_chunking_pass_reports_nothing() {
        let v = scratch("progress-speculative");
        for n in ["a", "b"] {
            note(&v, n);
        }
        let cfg = Config::default();
        let lang = LangConfig::default();
        // First run builds the index; the second is incremental over a changed
        // note, which is when the speculative pass has something to do.
        cmd_index_lexical(
            &v,
            true,
            false,
            &lang,
            false,
            &cfg,
            &mut Journal::quiet(),
            &Cancel::default(),
        )
        .unwrap();
        let a = v.join("a.org");
        fs::write(&a, format!("{}\nmore prose\n", fs::read_to_string(&a).unwrap())).unwrap();

        let (mut j, log) = watched();
        cmd_index_lexical(&v, false, false, &lang, false, &cfg, &mut j, &Cancel::default())
            .unwrap();

        let seen = lock(&log);
        let chunk_ends = seen.iter().filter(|s| s.phase == "chunk" && s.last).count();
        assert!(chunk_ends <= 1, "at most one chunking pass may report: {seen:?}");
    }

    /// An editor calls `index` on every save, so a vault full of one problem
    /// must not ship the same problem hundreds of times per keystroke.
    #[test]
    fn a_flood_of_one_kind_is_counted_rather_than_carried() {
        let mut j = Journal::quiet();
        for i in 0..REMARK_CAP + 7 {
            j.remark(Remark::new("unreadable-file", "no".into()).at(format!("{i}.org")));
        }
        j.remark(Remark::new("index-rebuilt", "once".into()));
        let rs = j.drain();
        assert_eq!(rs.iter().filter(|r| r.kind == "unreadable-file").count(), REMARK_CAP);
        assert_eq!(rs.iter().filter(|r| r.kind == "index-rebuilt").count(), 1, "caps are per kind");
        let cut: Vec<&Remark> = rs.iter().filter(|r| r.kind == "truncated").collect();
        assert_eq!(cut.len(), 1);
        assert!(
            cut[0].message.contains("7 more"),
            "says how many were dropped: {}",
            cut[0].message
        );
    }

    /// A private policy wins outright, and nothing is merged.
    ///
    /// The point of the two homes: index somebody else's shared folder your own
    /// way, without writing your settings into their tree.
    #[test]
    fn a_private_policy_wins_over_the_shared_one() {
        let state = scratch("policy-private");
        let notes = state.parent().unwrap().join("policy-private-notes");
        fs::create_dir_all(&notes).unwrap();
        note(&notes, "alpha");
        fs::write(vault_file(&state), r#"{"notes":"../policy-private-notes"}"#).unwrap();
        let root = notes_root(&state).unwrap();

        // Beside the notes, and it is used.
        fs::write(notes.join(CONFIG_FILE), r#"{"fold_diacritics":true}"#).unwrap();
        assert!(resolve_config(&state, &root, None).unwrap().fold_diacritics);

        // Beside the cache directory, and it replaces the other one whole:
        // folding is back at its default, and the tags are the private file's.
        fs::write(state.join(CONFIG_FILE), r#"{"exclude_tagged":["private"]}"#).unwrap();
        let private = resolve_config(&state, &root, None).unwrap();
        assert!(!private.fold_diacritics, "nothing is merged in from the shared file");
        assert_eq!(private.exclude_tagged, vec!["private"]);
    }

    /// An index this binary cannot read is not blamed on the policy.
    ///
    /// This is what lets a future version key on a setting it did not key on
    /// before: raise the layout number with it, and the run says the index
    /// predates this tool rather than accusing the reader of an edit. Without
    /// the ordering, the policy hash is compared first and always disagrees,
    /// because the key it is computed from has just gained a field.
    #[test]
    fn an_out_of_date_index_is_not_reported_as_a_policy_change() {
        let v = scratch("layout-first");
        let cfg = Config::default();
        let lang = LangConfig::default();
        cmd_index_lexical(
            &v,
            true,
            false,
            &lang,
            false,
            &cfg,
            &mut Journal::quiet(),
            &Cancel::default(),
        )
        .unwrap();

        // A record this binary can read reports its policy, and the policy
        // agrees, so nothing is refused.
        let dir = state_dir(&v);
        assert_eq!(recorded_lex_policy(&dir), Some(cfg.hash_for(Target::Lexical)));

        // Now the same record under a layout this binary does not know, and a
        // policy that disagrees.  The policy must not be consulted at all.
        let path = lex_manifest_path(&dir);
        let mut m: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        m["key"] = serde_json::json!("v4 langs=en fold=false");
        m["config"] = serde_json::json!(42u64);
        fs::write(&path, serde_json::to_vec(&m).unwrap()).unwrap();
        assert_eq!(recorded_lex_policy(&dir), None, "an unreadable layout records no policy");
        check_config(recorded_lex_policy(&dir), &cfg, Target::Lexical, CLI_REMEDY)
            .expect("the layout is the complaint, not the policy");
    }

    /// The old home of the policy is refused rather than read or ignored.
    ///
    /// It used to be copied inside the state directory, which is a cache.
    /// Ignoring one left there would index under the defaults and report
    /// success, losing every setting silently.
    #[test]
    fn a_policy_left_in_the_cache_directory_is_refused_by_name() {
        let v = scratch("old-policy-place");
        fs::create_dir_all(state_dir(&v)).unwrap();
        fs::write(state_dir(&v).join("config.json"), r#"{"fold_diacritics":true}"#).unwrap();
        let e = resolve_config(&v, &v, None).unwrap_err().to_string();
        assert!(e.contains("no longer read"), "says it is not read: {e}");
        assert!(e.contains(CONFIG_FILE), "and where it belongs: {e}");
    }

    /// A policy that will not read stops the command.
    ///
    /// It used to be cached inside the state directory, where an unparseable
    /// copy fell back to the defaults and said so — because that directory is a
    /// cache and a schema change must not brick every command.  The file is the
    /// user's own now, like the exclusion list beside it, so a mistake in it is
    /// an error: falling back would index under settings they did not ask for
    /// and report success.
    #[test]
    fn a_policy_that_will_not_read_stops_the_command() {
        let v = scratch("policy-file");
        fs::write(v.join(CONFIG_FILE), r#"{"from_an_older_schema":1}"#).unwrap();
        assert!(resolve_config(&v, &v, None).is_err(), "a mistake in it is not indexed around");

        // No file at all is the ordinary case, and it means the defaults.
        fs::remove_file(v.join(CONFIG_FILE)).unwrap();
        assert_eq!(resolve_config(&v, &v, None).unwrap(), Config::default());

        // A file the caller names for a dry run is theirs in the same way.
        let named = v.join("theirs.json");
        fs::write(&named, r#"{"from_an_older_schema":1}"#).unwrap();
        assert!(resolve_config(&v, &v, Some(&named)).is_err());
    }

    /// Languages and folding are set in the policy file and nowhere else.
    ///
    /// Which index each of them *defines* is
    /// `the_language_list_defines_both_indexes_and_folding_only_one`; this is the
    /// other half, and the one that keeps them from becoming flags again. A
    /// language set that reverts to its default rebuilds the lexical index with
    /// English alone, silently losing German and Italian stemming, because the
    /// analyzer key changes legitimately and nothing looks wrong.
    #[test]
    fn languages_and_folding_are_policy_and_stick() {
        let from_file: Config =
            serde_json::from_str(r#"{"languages":["en-US","de-DE"],"fold_diacritics":true}"#)
                .unwrap();
        assert_eq!(from_file.languages, vec!["en-US", "de-DE"]);
        assert!(from_file.fold_diacritics);
        // Order is preserved rather than sorted, unlike `exclude_tagged`: the
        // first entry is the vault's default for an unknown declaration.
        let reversed: Config =
            serde_json::from_str(r#"{"languages":["de-DE","en-US"],"fold_diacritics":true}"#)
                .unwrap();
        assert_ne!(
            from_file.hash_for(Target::Lexical),
            reversed.hash_for(Target::Lexical),
            "the order is policy"
        );
        // Where a set really is a set, the order does not reach the hash.
        let tags = |s: &str| -> Config { serde_json::from_str(s).unwrap() };
        assert_eq!(
            tags(r#"{"exclude_tagged":["ARCHIVE","noexport"]}"#).hash_for(Target::Lexical),
            tags(r#"{"exclude_tagged":["noexport","ARCHIVE"]}"#).hash_for(Target::Lexical)
        );
    }

    #[test]
    fn a_changed_policy_is_refused_and_a_reordered_one_is_not() {
        let old = Config::default();
        let new = Config { exclude_tagged: vec![], ..Config::default() };
        let t = Target::Semantic;
        assert!(check_config(Some(old.hash_for(t)), &old, t, CLI_REMEDY).is_ok());
        let err = check_config(Some(old.hash_for(t)), &new, t, CLI_REMEDY).unwrap_err().to_string();
        assert!(err.contains(CONFIG_FILE), "names the file to look in: {err}");
        assert!(err.contains("--full"), "and how to proceed: {err}");
        // Nothing stored yet is not a mismatch.
        assert!(check_config(None, &new, t, CLI_REMEDY).is_ok());

        // A lexical-only change must not invalidate the semantic index: an
        // embedding cannot be affected by what BM25 indexes.
        let mut lex_only = Config::default();
        lex_only.blocks.src.lexical = false;
        assert_eq!(
            lex_only.hash_for(Target::Semantic),
            old.hash_for(Target::Semantic),
            "a lexical-only edit must not cost a re-embed"
        );
        assert_ne!(lex_only.hash_for(Target::Lexical), old.hash_for(Target::Lexical));

        // Reordering a list is not a change.  The hash is over what the policy
        // means, so writing two tags the other way round costs nothing —
        // which matters more now that the file is hand-written by design.
        let reordered = Config {
            exclude_tagged: vec!["ARCHIVE".into(), "noexport".into()],
            ..Config::default()
        };
        for target in [Target::Semantic, Target::Lexical] {
            assert_eq!(
                reordered.hash_for(target),
                old.hash_for(target),
                "order is not a difference, {target:?}"
            );
        }
    }

    /// The label rides alongside the sentence, never inside it.
    ///
    /// Everything a person sees — the CLI's output, the JSON-RPC `message` — is
    /// composed exactly as before, so this is a guard against the label leaking
    /// into prose the moment someone changes how `Fault` is carried.
    #[test]
    fn a_label_does_not_disturb_the_message_it_labels() {
        let e = fault("test-kind", serde_json::json!({ "n": 1 }), "the sentence".into());
        assert_eq!(e.to_string(), "the sentence");
        // anyhow's Debug renders the whole chain, and that is what `fn main`
        // prints: a second line here would be a visible CLI regression.
        assert_eq!(format!("{e:?}"), "the sentence");
        let f = e.downcast_ref::<Fault>().expect("the label survives the trip through anyhow");
        assert_eq!(f.kind, "test-kind");
        assert_eq!(
            serde_json::to_value(f).unwrap(),
            serde_json::json!({ "kind": "test-kind", "n": 1 })
        );
    }

    /// The one condition a client is expected to turn into a prompt, so it must
    /// arrive as data and not as a sentence to match against.
    #[test]
    fn config_drift_arrives_labelled_and_says_which_index() {
        let old = Config::default();
        let new = Config { exclude_tagged: vec![], ..Config::default() };
        let t = Target::Semantic;
        let e = check_config(Some(old.hash_for(t)), &new, t, CLI_REMEDY).unwrap_err();
        let f = e.downcast_ref::<Fault>().expect("drift is a labelled fault");
        assert_eq!(f.kind, "config-drift");
        assert_eq!(f.data["target"], "semantic");
        assert_eq!(f.data["remedy"], "reindex-full");
        // No list of settings: the index records a hash, not a copy of the
        // policy, so there is nothing to name and nothing to promise a client.
        assert!(f.data.get("changed").is_none(), "nothing claims to name a setting: {:?}", f.data);
    }

    /// The weights are a level deeper than a first guess puts them, and mostly in
    /// a file whose name is not `model.onnx`.
    ///
    /// Both were bugs: a flat scan reported `null` for a cached model, and taking
    /// the first match would report 546 kB for `e5-large`, whose 2.2 GB live in
    /// `model.onnx_data` beside it. Offline, because the integration test that
    /// covers this needs a model in the cache and would pass on a machine without
    /// one — which is the case where a regression here goes unseen.
    #[test]
    fn weights_are_found_at_any_depth_and_summed() {
        let root = scratch("onnx");
        let snap = root.join("snapshots").join("abc123");
        fs::create_dir_all(snap.join("onnx")).unwrap();
        // Where hf-hub actually puts them, and how the large models split them.
        fs::write(snap.join("onnx").join("model.onnx"), vec![0u8; 500]).unwrap();
        fs::write(snap.join("onnx").join("model.onnx_data"), vec![0u8; 4000]).unwrap();
        // Cached beside them, and none of it weights.
        fs::write(snap.join("tokenizer.json"), vec![0u8; 9000]).unwrap();
        fs::write(snap.join("config.json"), vec![0u8; 70]).unwrap();

        assert_eq!(
            onnx_bytes(&root.join("snapshots")),
            4500,
            "both weight files, and nothing that is not one"
        );
        assert_eq!(onnx_bytes(&root.join("nonesuch")), 0, "an absent cache is nought, not a panic");
    }

    /// A model half-downloaded is not a model, and byte counts cannot say so.
    ///
    /// `e5-large` is a 546 kB `model.onnx` followed by a 2.2 GB
    /// `model.onnx_data`. For the minutes between them the small one is on disk
    /// and the large one is not, and anything weighing the bytes calls that
    /// cached — which sends a search into hf-hub to contend for the flock the
    /// running index is holding, and to spend five seconds of the loop failing.
    #[test]
    fn a_half_downloaded_model_is_not_cached() {
        let root = scratch("partial");
        let snaps = root.join("snapshots");
        let snap = snaps.join("abc123");
        fs::create_dir_all(&snap).unwrap();
        let small = "model.onnx".to_string();
        let large = "model.onnx_data".to_string();

        fs::write(snap.join(&small), vec![0u8; 546]).unwrap();
        assert!(all_present(&snaps, &[&small]), "the file it asked for is here");
        assert!(!all_present(&snaps, &[&small, &large]), "and the one still coming is not");

        fs::write(snap.join(&large), vec![0u8; 2200]).unwrap();
        assert!(all_present(&snaps, &[&small, &large]), "both, once the second lands");

        // An empty or absent cache is "no", and neither is a panic.  Note this is
        // the one direction the caller must not be wrong in, so `weights_cached`
        // turns an unreadable *root* into "yes" rather than coming here at all.
        assert!(!all_present(&root.join("nonesuch"), &[&small]));
        fs::create_dir_all(root.join("empty")).unwrap();
        assert!(!all_present(&root.join("empty"), &[&small]), "no revisions is not cached");

        // A dangling pointer reads as absent: hf-hub writes the blob first and
        // links to it after, so a link with nothing behind it is a file that
        // never finished.
        let dangling = snaps.join("def456");
        fs::create_dir_all(&dangling).unwrap();
        std::os::unix::fs::symlink(root.join("gone"), dangling.join("model.onnx")).unwrap();
        fs::remove_file(snap.join(&small)).unwrap();
        assert!(!all_present(&snaps, &[&small]), "a link to nothing is not a file");
    }

    /// A chunk table is summed rather than guessed at from the count, so the
    /// figure has to move with the contents.
    #[test]
    fn a_chunk_table_is_measured_by_what_it_holds() {
        let bare = vec![at("a.org", "H", 1)];
        let wordy = vec![Chunk {
            path: "a-rather-longer-path-than-the-other-one.org".into(),
            heading: "Top > Middle > Bottom > Deeper still".into(),
            tags: vec!["one".into(), "two".into(), "three".into()],
            id: Some("11111111-2222-3333-4444-555555555555".into()),
            ..at("a.org", "H", 1)
        }];
        let empty: Vec<Chunk> = Vec::new();

        assert_eq!(table_bytes(&empty), 0, "nothing held, nothing reported");
        assert!(
            table_bytes(&bare) >= std::mem::size_of::<Chunk>() as u64,
            "the struct itself counts, not only its heap"
        );
        assert!(
            table_bytes(&wordy) > table_bytes(&bare),
            "longer strings, more tags and an :ID: all cost something"
        );
    }

    /// The one figure in `memory` that covers the runtime. Platform code, so worth
    /// a test that fails loudly on a target where it silently answers `None`.
    #[test]
    fn the_process_can_say_how_resident_it_is() {
        let n = rss().expect("a supported platform reports its own size");
        assert!(n > 1_000_000, "a running test process is more than a megabyte: {n}");
    }

    /// One writer at a time, and the claim outlives neither its owner nor its
    /// scope.
    #[test]
    fn a_vault_is_claimed_by_one_writer_at_a_time() {
        let v = scratch("claim");
        let held = Claim::on(&v).expect("nothing holds it yet");
        let refused = Claim::on(&v).expect_err("a second writer must not proceed");
        assert_eq!(
            refused.downcast_ref::<Fault>().map(|f| f.kind),
            Some("indexing"),
            "labelled, so a client waits rather than showing a failure"
        );
        drop(held);
        Claim::on(&v).expect("and released, the vault is free again");
    }

    /// **Ctrl-C is the documented way to stop a run**, and it leaves no chance to
    /// release anything — so a lock whose owner is gone must never wedge a vault.
    /// This is the routine case, not the exotic one.
    #[test]
    fn a_claim_whose_owner_has_died_is_taken_over() {
        let v = scratch("claim-corpse");
        // A pid that certainly no longer exists, rather than a large number that
        // might: recently-exited pids are not reused until the range wraps.
        let mut gone = std::process::Command::new("true").spawn().unwrap();
        gone.wait().unwrap();
        fs::create_dir_all(state_dir(&v)).unwrap();
        fs::write(state_dir(&v).join("index.lock"), gone.id().to_string()).unwrap();

        Claim::on(&v).expect("a corpse does not hold a vault");
    }

    /// The one lock that cannot be asked about: a process killed between
    /// `create_new` and writing its pid leaves no owner to test for liveness.
    ///
    /// Age settles it, and deliberately in one direction only — a fresh one is
    /// assumed live, because stealing from a live owner is the two-writer
    /// corruption the whole mechanism exists to prevent. Waiting too long merely
    /// costs patience, and the message says which file to remove.
    #[test]
    fn a_claim_with_no_owner_is_waited_out_before_it_is_taken() {
        let v = scratch("claim-nameless");
        let lock = state_dir(&v).join("index.lock");
        fs::create_dir_all(state_dir(&v)).unwrap();
        fs::write(&lock, "").unwrap();

        let refused = Claim::on(&v).expect_err("fresh, so assumed to be held");
        assert!(
            refused.to_string().contains("index.lock"),
            "and names the file, so a wedge is a deletion rather than a mystery: {refused}"
        );

        // Backdated past the grace period, which is the only way to reach that
        // branch without waiting a minute in a test.
        fs::OpenOptions::new()
            .write(true)
            .open(&lock)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - FORSAKEN_AFTER * 2)
            .unwrap();
        Claim::on(&v).expect("old enough that nothing is coming back for it");
    }

    /// An index too old to read is a different problem from one that was never
    /// built, and a client offering "reindex" for one and "index" for the other
    /// must be able to tell them apart without reading English.
    #[test]
    fn a_stale_layout_and_a_missing_index_are_distinguishable() {
        let v = scratch("faults");
        let m = model_named(DEFAULT_MODEL).unwrap();
        let dir = semantic_dir(&v, m);
        let missing = read_chunks(&dir, m).unwrap_err();
        assert_eq!(missing.downcast_ref::<Fault>().map(|f| f.kind), Some("no-index"));

        fs::create_dir_all(&dir).unwrap();
        let stale = Manifest {
            version: INDEX_VERSION - 1,
            config: 0,
            exclude: 0,
            model: m.name.into(),
            dim: m.dim,
            files: Default::default(),
            stamps: Default::default(),
        };
        fs::write(dir.join("manifest.json"), serde_json::to_vec(&stale).unwrap()).unwrap();
        let e = read_chunks(&dir, m).unwrap_err();
        let f = e.downcast_ref::<Fault>().expect("a layout mismatch is labelled");
        assert_eq!(f.kind, "index-layout");
        assert_eq!(f.data["found"], INDEX_VERSION - 1);
        assert_eq!(f.data["expected"], INDEX_VERSION);
    }

    #[test]
    fn an_unknown_flag_is_refused_rather_than_ignored() {
        let args: Vec<String> =
            ["org-semantic", "index", "/v", "--fulll"].iter().map(|s| s.to_string()).collect();
        let err = reject_unknown_flags(&args, 3, &["--full", "--model"]).unwrap_err().to_string();
        assert!(err.contains("--fulll"), "names the offender: {err}");
        assert!(err.contains("--full"), "and lists what is accepted: {err}");

        // A command with no options at all still says so, rather than trailing
        // off with an empty list.
        let none = reject_unknown_flags(&args, 3, &[]).unwrap_err().to_string();
        assert!(none.contains("takes no options"), "{none}");

        // Values are not flags, and must not be mistaken for them.
        let ok: Vec<String> = ["org-semantic", "index", "/v", "--model", "e5-small"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert!(reject_unknown_flags(&ok, 3, &["--full", "--model"]).is_ok());
    }

    #[test]
    fn a_flag_is_not_a_vault() {
        // `index --model e5-small` used to take `--model` as the vault and fail
        // several layers down with "No such file or directory".
        let args: Vec<String> = ["org-semantic", "index", "--model", "e5-small"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let err = vault_arg(&args, "index <vault>").unwrap_err().to_string();
        assert!(err.contains("--model"), "names what it got: {err}");
        assert!(err.contains("usage"), "and how to fix it: {err}");

        let ok: Vec<String> =
            ["org-semantic", "index", "/tmp/v"].iter().map(|s| s.to_string()).collect();
        assert_eq!(vault_arg(&ok, "index <vault>").unwrap(), Path::new("/tmp/v"));
    }

    /// Each model's tokenizer must be its own: the 512-token limit is enforced
    /// with it, and BGE's WordPiece counts a German sentence ~50% higher than
    /// E5's XLM-RoBERTa (66 tokens against 44 on the same paragraph).  This was
    /// hardcoded to BGE and silently mismeasured every other model.
    #[test]
    fn a_tokenizer_belongs_to_its_model() {
        let bge = model_cache_root(model_named("bge-small-en").unwrap()).unwrap();
        let e5 = model_cache_root(model_named("e5-small").unwrap()).unwrap();
        assert_ne!(bge, e5);
        assert!(bge.ends_with("models--Xenova--bge-small-en-v1.5"), "{bge:?}");
        assert!(e5.ends_with("models--intfloat--multilingual-e5-small"), "{e5:?}");
    }

    #[test]
    fn the_baseline_is_the_corpus_noise_floor() {
        // Orthonormal vectors: every unrelated pair scores exactly 0, so the
        // floor is 0 and a perfect match stands far above it.
        let dim = 8;
        let mut v = vec![0.0f32; dim * dim];
        for i in 0..dim {
            v[i * dim + i] = 1.0;
        }
        let b = Baseline::of(&v, dim).unwrap();
        assert!(b.mean.abs() < 1e-6, "an orthogonal corpus has a zero floor: {}", b.mean);
        assert!(b.z(1.0) > 100.0, "and a perfect match towers over it");

        // Every vector pointing the same way is anisotropy in miniature: the
        // floor sits at 1.0, so a perfect match is worth nothing above it —
        // which is why the raw score alone says so little.
        let mut same = Vec::new();
        for _ in 0..dim {
            same.push(1.0f32);
            same.extend(std::iter::repeat_n(0.0, dim - 1));
        }
        let b2 = Baseline::of(&same, dim).unwrap();
        assert!((b2.mean - 1.0).abs() < 1e-6, "floor at 1.0: {}", b2.mean);
        assert!(b2.z(1.0).abs() < 1.0, "nothing stands out: {}", b2.z(1.0));
    }

    /// `Rng` draws the same numbers on every run, and the values are pinned.
    ///
    /// Two callers depend on it.  `Baseline` promises that one index reports the
    /// same z-scores every time, and the embed loop uses it to shuffle the batch
    /// order.  Seed it from the clock and the first promise breaks silently: the
    /// scores move a little between runs of a search over an unchanged index, and
    /// nothing fails.
    ///
    /// The literals are what make this a gate.  Asserting only that two `Rng`s
    /// agree passes under a clock seed whenever both are built inside the same
    /// tick, and asserting only that `Baseline` is reproducible passes for the
    /// degenerate corpora in `the_baseline_is_the_corpus_noise_floor`, where
    /// every pair scores the same and the sample does not matter.
    #[test]
    fn the_random_numbers_are_the_same_on_every_run() {
        let mut rng = Rng::new();
        let drawn: Vec<usize> = (0..6).map(|_| rng.next()).collect();
        assert_eq!(
            drawn,
            [1068897285, 1916308675, 445359392, 828837885, 1984023446, 108825369],
            "the seed or the generator changed; z-scores move with it"
        );

        // A corpus where the sample really does decide the answer: 64 vectors
        // that are neither orthogonal nor parallel, so two different draws of
        // 20k pairs would land on different means.
        let (n, dim) = (64, 8);
        let mut v = vec![0.0f32; n * dim];
        for i in 0..n {
            for d in 0..dim {
                v[i * dim + d] = (((i * 31 + d * 17) % 23) as f32 / 23.0) - 0.4;
            }
            let norm = v[i * dim..(i + 1) * dim].iter().map(|x| x * x).sum::<f32>().sqrt();
            v[i * dim..(i + 1) * dim].iter_mut().for_each(|x| *x /= norm);
        }
        let (a, b) = (Baseline::of(&v, dim).unwrap(), Baseline::of(&v, dim).unwrap());
        assert_eq!((a.mean, a.sd), (b.mean, b.sd), "the same vectors give the same floor");
    }

    /// A run given a model uses it, and loads no second one.
    ///
    /// This is the whole of what replaced `Lend`, and it is one edit from being
    /// undone: reinstate a chunk-count threshold and a long run quietly holds a
    /// second set of weights again — 229 MB on the smallest model, and never
    /// returned, because RSS does not fall when a run ends.  Nothing about that
    /// is visible in a reply, so only this says it.
    ///
    /// `cmd_index` prints "model loaded" exactly where it loads one, so the
    /// journal is the witness.  The `None` half is what makes it a gate rather
    /// than an assertion about a string that might have moved: the same run,
    /// lent nothing, must say it.
    ///
    /// `--ignored` because both halves embed for real.
    #[test]
    #[ignore = "needs an embedding model in the cache"]
    fn a_run_given_a_model_does_not_load_another() {
        let v = scratch("lent-model");
        // Comfortably more chunks than the threshold that used to send a long
        // run off to load its own model (`4 * BATCH`).  A smaller vault cannot
        // tell the two behaviours apart: the old code shared for short runs too,
        // so the test would pass with the threshold back in place.
        for i in 0..100 {
            fs::write(v.join(format!("n{i:03}.org")), format!("#+title: N{i}\n* S{i}\nAtoms.\n"))
                .unwrap();
        }
        let m = model_named(DEFAULT_MODEL).unwrap();
        let said = |lend: Option<&Mutex<TextEmbedding>>| {
            let log = v.join("run.log");
            let mut j =
                Journal::with(Box::new(fs::File::create(&log).unwrap()), Box::new(io::sink()));
            cmd_index(&v, true, false, m, &Config::default(), &mut j, lend, &Cancel::default())
                .unwrap();
            drop(j);
            fs::read_to_string(&log).unwrap()
        };

        let ours = Mutex::new(model_with(m.which.clone(), None, false).unwrap());
        assert!(
            !said(Some(&ours)).contains("model loaded"),
            "lent a model, the run must embed with it and load nothing"
        );
        assert!(
            said(None).contains("model loaded"),
            "and lent none it must load one, or the check above passes on a \
             message that simply moved"
        );
    }

    /// The batch order changes nothing about the index it produces.
    ///
    /// Two seeds, one vault, two full rebuilds, and `vectors.f32` compared byte
    /// for byte.  The seeds give different permutations of the *same* batches, so
    /// each batch keeps its members and fastembed pads it to the same length.
    /// Only the moment each batch runs differs.
    ///
    /// It guards our write-back more than it guards fastembed.  A vector is
    /// written to `pending[i]`, the slot of the chunk it belongs to.  Write them
    /// out in the order the batches finish instead and every vector lands against
    /// the wrong chunk, while the count still matches, so `load_index` sees
    /// nothing wrong and every search answers with the wrong note.
    ///
    /// `--ignored` because it embeds for real, twice.
    #[test]
    #[ignore = "needs an embedding model in the cache"]
    fn the_batch_order_does_not_change_the_vectors() {
        let v = scratch("batch-order");
        for i in 0..120 {
            // Lengths spread widely, so the sort makes batches that really do
            // differ from each other and a reordering is worth something.
            let body = "trapped atoms in an optical lattice. ".repeat(1 + i % 25);
            fs::write(v.join(format!("n{i:03}.org")), format!("#+title: N{i}\n* S{i}\n{body}\n"))
                .unwrap();
        }
        let m = model_named(DEFAULT_MODEL).unwrap();
        let (a, b) = (SEED, 0x9E37_79B9_7F4A_7C15);

        // The running token count is the witness that the orders really differed.
        // Each batch adds its own tokens, so the sequence of partial sums is the
        // order, read back from the run itself.  Without this the test passes for
        // the wrong reason if `shuffle_seed` ever stops reading the override:
        // both runs then use one seed, and identical vectors prove nothing.
        let build = |seed: u64| {
            SEED_OVERRIDE.with(|s| s.set(seed));
            let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let sink = seen.clone();
            let mut j = Journal::quiet();
            j.watch = Some(Box::new(move |p| {
                if p.phase == "embed" {
                    sink.lock().unwrap().push(p.tokens);
                }
            }));
            cmd_index(&v, true, false, m, &Config::default(), &mut j, None, &Cancel::default())
                .unwrap();
            drop(j);
            let steps = seen.lock().unwrap().clone();
            (fs::read(semantic_dir(&v, m).join("vectors.f32")).unwrap(), steps)
        };
        let (first, steps_a) = build(a);
        let (second, steps_b) = build(b);
        SEED_OVERRIDE.with(|s| s.set(SEED));

        assert!(steps_a.len() > 3, "too few batches for an order to mean anything");
        assert_ne!(
            steps_a, steps_b,
            "the two runs embedded in the same order, so this proves nothing"
        );
        assert_eq!(steps_a.last(), steps_b.last(), "and yet both ran every batch exactly once");
        assert_eq!(first.len(), second.len(), "the same vault gives the same number of vectors");
        assert!(first == second, "the batch order changed the vectors");
    }

    #[test]
    fn several_model_indexes_coexist_and_are_chosen_between() {
        let v = scratch("choose-model");
        let a = note(&v, "alpha");
        assert!(choose_index(&v, None).is_err(), "nothing is built yet");

        seed(&v, &[a.as_str()]);
        let dflt = model_named(DEFAULT_MODEL).unwrap();
        assert_eq!(choose_index(&v, None).unwrap().name, dflt.name);

        // A second model is built *beside* the first, not over it — which is the
        // point: comparing two models must not cost re-embedding for the one you
        // already had.
        let other = model_named("e5-small").unwrap();
        save_index(
            &semantic_dir(&v, other),
            other,
            &Config::default(),
            0,
            &[],
            &[],
            Default::default(),
            Default::default(),
        )
        .unwrap();
        assert_eq!(built_models(&v).len(), 2, "both survive");
        assert!(sem(&v).join("vectors.f32").exists(), "the first is untouched");

        assert_eq!(choose_index(&v, Some(other)).unwrap().name, "e5-small");
        assert_eq!(choose_index(&v, None).unwrap().name, dflt.name, "default breaks the tie");
        // Naming a model with no index is an error, not a silent fallback: it
        // would otherwise answer from vectors the caller did not ask for.
        assert!(choose_index(&v, Some(model_named("e5-large").unwrap())).is_err());
    }

    #[test]
    fn save_and_load_round_trip() {
        let v = scratch("roundtrip");
        let a = note(&v, "alpha");
        seed(&v, &[a.as_str()]);
        let ix = loaded(&sem(&v), model_named(DEFAULT_MODEL).unwrap()).unwrap();
        assert_eq!(ix.chunks.len(), 1);
        assert_eq!(ix.vectors.len(), model_named(DEFAULT_MODEL).unwrap().dim);
        assert_eq!(ix.by_path.get(&a).map(Vec::len), Some(1));
    }

    #[test]
    fn a_truncated_vector_file_is_rejected_rather_than_trusted() {
        let v = scratch("mismatch");
        let a = note(&v, "alpha");
        seed(&v, &[a.as_str()]);
        let f = sem(&v).join("vectors.f32");
        let mut bytes = fs::read(&f).unwrap();
        bytes.truncate(bytes.len() - 4);
        fs::write(&f, bytes).unwrap();
        assert!(
            loaded(&sem(&v), model_named(DEFAULT_MODEL).unwrap()).is_none(),
            "positional coupling means a mismatch returns wrong answers, not errors"
        );
    }

    /// The same guard on the other side, where it had been lost.
    ///
    /// `Server::refresh` decoded the pair for itself and omitted the length
    /// check, so a torn file installed a mispaired cache and every query
    /// afterwards named the wrong note, with nothing failing.  There is one
    /// reader now, and this is what makes that worth having.
    #[test]
    fn the_searching_reader_rejects_a_truncated_vector_file() {
        let v = scratch("mismatch-search");
        let a = note(&v, "alpha");
        seed(&v, &[a.as_str()]);
        let m = model_named(DEFAULT_MODEL).unwrap();
        assert!(Index::read(&sem(&v), m).is_ok(), "the premise: it reads before being cut");

        let f = sem(&v).join("vectors.f32");
        let mut bytes = fs::read(&f).unwrap();
        bytes.truncate(bytes.len() - 4);
        fs::write(&f, bytes).unwrap();

        let Err(e) = Index::read(&sem(&v), m) else { panic!("a truncated pair must be refused") };
        assert_eq!(e.downcast_ref::<Fault>().map(|f| f.kind), Some("index-corrupt"));
    }

    /// The commit rule: the manifest is what says an index exists.
    ///
    /// Both halves are asserted, because each fails differently. A run must
    /// leave nothing staged behind it — litter would be read as an index next
    /// time someone went looking by hand. And the state a crash mid-swap leaves,
    /// which is the manifest absent, must read as *no index* rather than as the
    /// old one: that is what makes losing the manifest cost a rebuild instead of
    /// answering from a chunk table the vectors no longer match.
    #[test]
    fn a_committed_index_leaves_nothing_staged_behind_it() {
        let v = scratch("commit");
        let a = note(&v, "alpha");
        seed(&v, &[a.as_str()]);
        let m = model_named(DEFAULT_MODEL).unwrap();

        let staged: Vec<String> = fs::read_dir(sem(&v))
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
            .filter(|n| n.ends_with(".new"))
            .collect();
        assert!(staged.is_empty(), "a committed run stages nothing: {staged:?}");

        // What a crash between the renames looks like from the next process.
        fs::remove_file(sem(&v).join("manifest.json")).unwrap();
        let Err(e) = Index::read(&sem(&v), m) else { panic!("no manifest means no index") };
        assert_eq!(e.downcast_ref::<Fault>().map(|f| f.kind), Some("no-index"));
        assert!(loaded(&sem(&v), m).is_none(), "and the indexer rebuilds rather than reuses");
        assert!(built_models(&v).is_empty(), "nothing offers it as built");
    }

    #[test]
    fn an_index_from_another_model_is_rejected() {
        let v = scratch("model");
        let a = note(&v, "alpha");
        seed(&v, &[a.as_str()]);
        let f = sem(&v).join("manifest.json");
        let mut m: serde_json::Value = serde_json::from_slice(&fs::read(&f).unwrap()).unwrap();
        m["model"] = serde_json::Value::String("SomeOtherModel".into());
        fs::write(&f, serde_json::to_vec(&m).unwrap()).unwrap();
        assert!(loaded(&sem(&v), model_named(DEFAULT_MODEL).unwrap()).is_none());
    }

    #[test]
    fn content_hash_is_stable_and_discriminating() {
        assert_eq!(content_hash(b"alpha"), content_hash(b"alpha"));
        assert_ne!(content_hash(b"alpha"), content_hash(b"alphb"));
        assert_ne!(content_hash(b""), content_hash(b"x"));
    }

    /// mtime is a filter, not the answer: a note whose timestamp moved but whose
    /// bytes are identical must be restamped and reused, never re-embedded.
    #[test]
    fn a_touched_note_is_restamped_without_re_embedding() {
        // Its own directory, and not the one
        // `a_stamp_that_moved_without_its_note_is_written_back` takes: `scratch`
        // begins with `remove_dir_all`, so whichever of the two started second
        // deleted the other's vault out from under it. Two failures in sixteen
        // runs, in whichever test lost, reported at whichever line next touched
        // the directory — `fs::write` of a note, or `loaded` finding no index.
        // That reads as a bug in the code under test rather than in the fixture,
        // which is why it went unexplained for a while.
        // `no_two_tests_share_a_scratch_directory` now holds it.
        let v = scratch("restamp-semantic");
        let a = note(&v, "alpha");
        seed(&v, &[a.as_str()]);
        let before = fs::read(sem(&v).join("vectors.f32")).unwrap();
        let old_stamp = loaded(&sem(&v), model_named(DEFAULT_MODEL).unwrap()).unwrap().stamps[&a];
        let abs = v.join(&a);

        // Move mtime without touching content.
        std::thread::sleep(std::time::Duration::from_millis(20));
        let body = fs::read(&abs).unwrap();
        fs::write(&abs, &body).unwrap();

        cmd_index(
            &v,
            false,
            false,
            model_named(DEFAULT_MODEL).unwrap(),
            &Config::default(),
            &mut Journal::quiet(),
            None,
            &Cancel::default(),
        )
        .unwrap();

        let ix = loaded(&sem(&v), model_named(DEFAULT_MODEL).unwrap()).unwrap();
        assert_eq!(
            fs::read(sem(&v).join("vectors.f32")).unwrap(),
            before,
            "identical content must not be re-embedded"
        );
        assert_ne!(ix.stamps[&a], old_stamp, "the new stamp must be recorded");
    }

    // -------------------------------------------------------------- grouping

    fn at(path: &str, heading: &str, line: usize) -> Chunk {
        Chunk {
            path: path.into(),
            id: None,
            heading: heading.into(),
            heading_line: line,
            start_line: line,
            end_line: line,
            tags: Vec::new(),
            todo: None,
            priority: None,
            lang: String::new(),
            hash: 0,
            text: format!("body at {line}"),
            embed_heading: None,
        }
    }

    /// Descending scores in the order given, which is the order `select` sees.
    fn ranked(cs: &[Chunk]) -> Vec<(f32, &Chunk)> {
        cs.iter().enumerate().map(|(i, c)| (1.0 - i as f32 / 1000.0, c)).collect()
    }

    /// Two meetings inside one `meetings.org` are two results, not one file
    /// wearing the title of whichever passage ranked highest.
    #[test]
    fn hits_are_grouped_by_node_rather_than_by_file() {
        let cs = vec![
            at("meetings.org", "Meetings > Meeting 021", 315),
            at("meetings.org", "Meetings > Meeting 030", 450),
        ];
        let g = select(&ranked(&cs), Limits::default());
        assert_eq!(g.len(), 2, "two nodes, two results");
        assert_eq!(g[0].heading, "Meetings > Meeting 021");
        assert_eq!(g[1].heading, "Meetings > Meeting 030");
    }

    /// The other direction: one section divided because it outran the budget
    /// is still one place in the vault, so it stays a single result.
    #[test]
    fn a_divided_section_stays_one_result() {
        let cs = vec![at("n.org", "N > S", 1), at("n.org", "N > S", 40)];
        let g = select(&ranked(&cs), Limits::default());
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].hits.len(), 2, "both passages hang under the one node");
    }

    /// Regression: `k` counted files, so a vault kept in three of them returned
    /// nine hits however large `k` was, with no way to ask for more.  The
    /// passage cap is what a large-file vault raises.
    #[test]
    fn the_per_file_cap_is_what_bounds_a_large_note() {
        let cs: Vec<Chunk> =
            (0..30).map(|i| at("meetings.org", &format!("M > Meeting {i}"), i * 10 + 1)).collect();

        let d = select(&ranked(&cs), Limits::default());
        assert_eq!(d.len(), DEFAULT_PER_FILE, "one file may not fill the whole list");

        let wide = select(&ranked(&cs), Limits { files: 8, per_file: 25 });
        assert_eq!(wide.len(), 25, "raising the passage cap reaches deeper into it");

        // Raising the *file* cap cannot help here: there is only one file.
        let more_files = select(&ranked(&cs), Limits { files: 50, per_file: DEFAULT_PER_FILE });
        assert_eq!(more_files.len(), DEFAULT_PER_FILE, "the two caps bound different things");
    }

    /// The property the file cap exists for, kept: one crowded note may not
    /// spend the whole list before a second note is reached.
    #[test]
    fn a_crowded_note_still_leaves_room_for_the_others() {
        let mut cs: Vec<Chunk> =
            (0..20).map(|i| at("big.org", &format!("B > Node {i}"), i + 1)).collect();
        cs.push(at("small.org", "Small", 1));
        let g = select(&ranked(&cs), Limits::default());
        assert_eq!(g.len(), DEFAULT_PER_FILE + 1);
        assert_eq!(g.last().unwrap().path, "small.org", "the runner-up note survives");
    }

    /// `files` counts notes, not nodes: a file already at the cap keeps
    /// contributing nodes, and a file beyond it contributes none.
    #[test]
    fn the_file_cap_counts_notes() {
        let cs =
            vec![at("a.org", "A > One", 1), at("b.org", "B > One", 1), at("a.org", "A > Two", 9)];
        let g = select(&ranked(&cs), Limits { files: 1, per_file: 5 });
        assert_eq!(g.len(), 2, "both of a.org's nodes, none of b.org's");
        assert!(g.iter().all(|x| x.path == "a.org"));
    }

    // ------------------------------------------------------------ org parsing

    #[test]
    fn headline_parts_are_separated() {
        let kw: Vec<String> = DEFAULT_TODO_KEYWORDS.iter().map(|s| s.to_string()).collect();
        let h = parse_headline("** TODO [#A] Fix the laser :hardware:urgent:", &kw).unwrap();
        assert_eq!(h.level, 2);
        assert_eq!(h.todo.as_deref(), Some("TODO"));
        assert_eq!(h.priority, Some('A'));
        assert_eq!(h.text, "Fix the laser");
        assert_eq!(h.tags, vec!["hardware", "urgent"]);
    }

    #[test]
    fn a_heading_without_markup_keeps_all_its_words() {
        let kw: Vec<String> = DEFAULT_TODO_KEYWORDS.iter().map(|s| s.to_string()).collect();
        let h = parse_headline("* GPU benchmarks", &kw).unwrap();
        assert_eq!(h.todo, None, "an all-caps word is not a keyword unless declared");
        assert_eq!(h.text, "GPU benchmarks");
        assert!(h.tags.is_empty());
    }

    /// A trailing `2:1` is a ratio, not a tag block.
    #[test]
    fn a_trailing_colon_run_that_is_not_tags_is_left_alone() {
        let kw: Vec<String> = DEFAULT_TODO_KEYWORDS.iter().map(|s| s.to_string()).collect();
        let h = parse_headline("* Duty cycle 2:1", &kw).unwrap();
        assert_eq!(h.text, "Duty cycle 2:1");
        assert!(h.tags.is_empty());
    }

    #[test]
    fn tags_are_inherited_from_ancestors_and_filetags() {
        let c = chunks_of(
            "#+title: T\n#+filetags: :physics:\n\n* Project :work:\nalpha\n\n** Sub :urgent:\nbeta\n\n* Other\ngamma\n",
        );
        let by = |needle: &str| c.iter().find(|x| x.text.trim() == needle).unwrap();
        assert_eq!(by("alpha").tags, vec!["physics", "work"]);
        assert_eq!(by("beta").tags, vec!["physics", "work", "urgent"], "inherits the ancestor");
        assert_eq!(by("gamma").tags, vec!["physics"], "sibling does not inherit");
    }

    #[test]
    fn todo_and_priority_are_inherited_by_the_body_beneath_them() {
        let c = chunks_of("#+title: T\n* TODO [#B] Task\nalpha\n\n** Detail\nbeta\n");
        let by = |needle: &str| c.iter().find(|x| x.text.trim() == needle).unwrap();
        assert_eq!(by("alpha").todo.as_deref(), Some("TODO"));
        assert_eq!(by("alpha").priority, Some('B'));
        assert_eq!(by("beta").todo.as_deref(), Some("TODO"), "nearest enclosing heading wins");
    }

    #[test]
    fn a_file_can_declare_its_own_todo_keywords() {
        let c = chunks_of("#+title: T\n#+TODO: LATER | SHIPPED\n* LATER Rewire\nalpha\n");
        assert_eq!(c[0].todo.as_deref(), Some("LATER"));
        assert_eq!(c[0].heading, "T > Rewire");
    }

    /// A planning line is metadata, like the tags and the TODO keyword beside
    /// it, and must not reach the text that gets embedded: in a project file
    /// nearly every heading carries one, so leaving them in would open most
    /// chunks with a date that says nothing about what the passage is.
    #[test]
    fn a_planning_line_is_metadata_and_is_not_embedded() {
        let c = chunks_of(
            "#+title: T\n* Task\nDEADLINE: <2026-09-01 Tue>\n:PROPERTIES:\n:ID: abc\n:END:\n\
             The mounts couple to the pulse tube.\n",
        );
        assert_eq!(c[0].text.trim(), "The mounts couple to the pulse tube.");
        assert_eq!(c[0].id.as_deref(), Some("abc"), "the drawer below it still resolves");
    }

    /// One line may carry several, which is what `org-element-planning-parser`
    /// loops over.
    #[test]
    fn several_planning_keywords_may_share_a_line() {
        let c = chunks_of(
            "#+title: T\n* Task\nSCHEDULED: <2026-08-20 Thu> DEADLINE: <2026-09-01 Tue>\nBody.\n",
        );
        assert_eq!(c[0].text.trim(), "Body.");
    }

    /// Position is the whole of what separates a deadline from a paragraph
    /// about one, so both of these stay: org requires the line immediately
    /// after the headline, and parses planning *before* the property drawer.
    #[test]
    fn a_deadline_anywhere_else_is_prose() {
        let below = chunks_of("#+title: T\n* Task\nSome prose.\nDEADLINE: <2026-09-01 Tue>\n");
        assert!(below[0].text.contains("DEADLINE:"), "not the line after the heading");

        let after_drawer = chunks_of(
            "#+title: T\n* Task\n:PROPERTIES:\n:ID: abc\n:END:\nDEADLINE: <2026-09-01 Tue>\n",
        );
        assert!(after_drawer[0].text.contains("DEADLINE:"), "planning precedes the drawer");
    }

    /// Org matches these case-sensitively — `org-element-planning-parser` binds
    /// `case-fold-search` to nil — so a sentence that opens with the word is
    /// prose.
    #[test]
    fn planning_keywords_are_matched_case_sensitively() {
        let c = chunks_of("#+title: T\n* Task\nDeadline: we agreed on the first of September.\n");
        assert!(c[0].text.contains("Deadline: we agreed"));
    }

    /// A budget the tool cannot honour is refused, not quietly replaced.
    ///
    /// Above the model's limit the tail would be truncated in silence; below
    /// twice `MIN_ROOM` the floor applies instead and the number does nothing.
    /// Both used to pass without comment — the first only became possible when
    /// the budget stopped being the same constant as the ceiling.
    #[test]
    fn a_budget_that_cannot_be_honoured_is_refused() {
        let at = |n: usize| {
            Config {
                chunk: Chunking { semantic_tokens: n, lexical_chars: 1500 },
                ..Config::default()
            }
            .check()
        };
        assert!(at(TOKEN_LIMIT + 1).is_err(), "past what the model reads");
        assert!(at(MIN_BODY / 2 - 1).is_err(), "too short to be worth embedding");
        assert!(at(TOKEN_LIMIT).is_ok());
        assert!(at(MIN_BODY / 2).is_ok());
        assert!(Config::default().check().is_ok(), "the defaults must pass their own check");
    }

    /// The lexical budget bounds the body alone, because that is all tantivy
    /// indexes: the heading goes into its own `title` field, never in front of
    /// the body. Subtracting it made a long-headed note's word chunks smaller
    /// than asked for, to leave room for something that was never added.
    #[test]
    fn only_the_semantic_budget_pays_for_the_heading() {
        let heading = para("h", 30);
        let note = format!("#+title: T\n* {heading}\n{}\n", para("w", 60));
        let cfg = Config {
            chunk: Chunking { semantic_tokens: 100, lexical_chars: 100 },
            ..Config::default()
        };
        let at = |target, b: &Budget| {
            chunk_file(
                Path::new("/v/n.org"),
                "n.org",
                &note,
                speaking!(&LangConfig::default()),
                &cfg,
                target,
                b,
            )
        };
        // 30 words of heading out of 100 leaves ~66 for the body, so 60 words fit.
        assert_eq!(at(Target::Semantic, &WORDS).len(), 1);
        // The word index counts characters and owes the heading nothing, so its
        // 100 characters are all for the body — which 60 words overrun.
        assert!(at(Target::Lexical, &LEXICAL_BUDGET).len() > 1);
        for c in at(Target::Lexical, &LEXICAL_BUDGET) {
            assert!(chars(&c.text) <= 100, "{} chars over a 100-char budget", chars(&c.text));
        }
    }

    /// The two indexes want opposite things from a date, so the policy is split
    /// the way `#+RESULTS:` is: no use to an embedding, an ordinary thing to
    /// look up by word.
    #[test]
    fn planning_is_kept_for_words_and_dropped_for_meaning_by_default() {
        let note = "#+title: T\n* Task\nDEADLINE: <2026-09-01 Tue>\nBody.\n";
        let of = |target| {
            chunk_file(
                Path::new("/v/n.org"),
                "n.org",
                note,
                None,
                &Config::default(),
                target,
                &UNSPLIT,
            )
        };
        assert!(!of(Target::Semantic)[0].text.contains("DEADLINE"), "noise to an embedding");
        assert!(of(Target::Lexical)[0].text.contains("DEADLINE: <2026-09-01 Tue>"), "searchable");
    }

    /// And either side can be turned round, which is the point of it being
    /// policy rather than a decision we made for everyone.
    #[test]
    fn planning_can_be_kept_or_dropped_on_either_side() {
        let note = "#+title: T\n* Task\nDEADLINE: <2026-09-01 Tue>\nBody.\n";
        let cfg = Config {
            planning_line: PlanningLinePolicy { semantic: true, lexical: false },
            ..Config::default()
        };
        let of =
            |target| chunk_file(Path::new("/v/n.org"), "n.org", note, None, &cfg, target, &UNSPLIT);
        assert!(of(Target::Semantic)[0].text.contains("DEADLINE"));
        assert!(!of(Target::Lexical)[0].text.contains("DEADLINE"));

        // And it reaches the hash of the index it governs, and only that one.
        let d = Config::default();
        assert_ne!(cfg.hash_for(Target::Semantic), d.hash_for(Target::Semantic));
        assert_ne!(cfg.hash_for(Target::Lexical), d.hash_for(Target::Lexical));
        let semantic_only = Config {
            planning_line: PlanningLinePolicy { semantic: true, ..d.planning_line },
            ..d.clone()
        };
        assert_eq!(
            semantic_only.hash_for(Target::Lexical),
            d.hash_for(Target::Lexical),
            "a semantic-only change must not cost a lexical rebuild"
        );
    }

    /// Regression: org lets a keyword carry a fast-selection key and logging
    /// spec — `WAIT(w@/!)` — and matches headings against the bare name.  We
    /// registered the whole token, which no heading can equal, so the keyword
    /// stayed in the title and was embedded with it.
    #[test]
    fn a_declared_keyword_may_carry_its_selection_key_and_logging_spec() {
        let c = chunks_of(
            "#+title: T\n#+TODO: TODO(t) WAIT(w@/!) NEXT(n) | DONE(d) CANCELLED(c@)\n\
             * WAIT Waiting on the vendor\nalpha\n\n* CANCELLED Dropped\nbeta\n",
        );
        let by = |needle: &str| c.iter().find(|x| x.text.trim() == needle).unwrap();
        assert_eq!(by("alpha").todo.as_deref(), Some("WAIT"));
        assert_eq!(by("alpha").heading, "T > Waiting on the vendor");
        assert_eq!(by("beta").todo.as_deref(), Some("CANCELLED"));
        assert_eq!(by("beta").heading, "T > Dropped");
    }

    /// `#+TYP_TODO:` declares keywords that name a who or a what rather than a
    /// stage.  Org treats it alongside `#+TODO:` and `#+SEQ_TODO:`; we used to
    /// ignore it, leaving "Sara" in the heading.
    #[test]
    fn typ_todo_declares_keywords_too() {
        let c =
            chunks_of("#+title: T\n#+TYP_TODO: Fred Sara Lucy | DONE\n* Sara Chase it\nalpha\n");
        assert_eq!(c[0].todo.as_deref(), Some("Sara"));
        assert_eq!(c[0].heading, "T > Chase it");
    }

    /// Org's default is `((sequence "TODO" "DONE"))` and nothing else, so a
    /// heading starting with NEXT is titled "NEXT …" until the vault says
    /// otherwise — which is what the user's own Emacs shows them.
    #[test]
    fn the_default_keywords_are_orgs_own_and_the_vault_may_widen_them() {
        let c = chunks_of("#+title: T\n* NEXT Rewire\nalpha\n");
        assert_eq!(c[0].todo, None, "NEXT is not an org keyword by default");
        assert_eq!(c[0].heading, "T > NEXT Rewire");

        let cfg = Config {
            todo_keywords: vec!["TODO".into(), "NEXT".into(), "DONE".into()],
            ..Config::default()
        };
        let c = chunk_file(
            Path::new("/vault/Note.org"),
            "Note.org",
            "#+title: T\n* NEXT Rewire\nalpha\n",
            None,
            &cfg,
            Target::Semantic,
            &UNSPLIT,
        );
        assert_eq!(c[0].todo.as_deref(), Some("NEXT"));
        assert_eq!(c[0].heading, "T > Rewire");
    }

    /// The keyword list decides what a heading *says*, so it must reach the
    /// embedded text — and therefore both indexes' policy hashes.
    #[test]
    fn changing_the_keywords_invalidates_both_indexes() {
        let a = Config::default();
        let b = Config { todo_keywords: vec!["TODO".into(), "NEXT".into()], ..a.clone() };
        for t in [Target::Semantic, Target::Lexical] {
            assert_ne!(a.hash_for(t), b.hash_for(t), "a keyword change is a real change");
        }
        // Still a set: restating it in another order is not a change.
        let reordered = Config {
            todo_keywords: vec!["DONE".into(), "TODO".into(), "DONE".into()],
            ..a.clone()
        };
        for t in [Target::Semantic, Target::Lexical] {
            assert_eq!(a.hash_for(t), reordered.hash_for(t), "order and repeats are not changes");
        }
        assert_ne!(
            b.hash_for(Target::Semantic),
            a.hash_for(Target::Semantic),
            "and a real change to the keywords does move it"
        );
    }

    #[test]
    fn tags_do_not_reach_the_embedded_text_or_the_heading() {
        let c = chunks_of("#+title: T\n#+filetags: :physics:\n* Section :work:\nbody\n");
        assert_eq!(c[0].heading, "T > Section");
        assert!(!c[0].text.contains("work"));
        assert_eq!(c[0].tags, vec!["physics", "work"]);
    }

    #[test]
    fn chunks_store_a_vault_relative_path() {
        let c = chunk_file(
            Path::new("/vault/sub/Note.org"),
            "sub/Note.org",
            "#+title: T\nbody\n",
            None,
            &Config::default(),
            Target::Semantic,
            &UNSPLIT,
        );
        assert_eq!(c[0].path, "sub/Note.org", "relative, so the vault can move");
    }

    // --------------------------------------------------------------- filters

    fn chunk_with(path: &str, tags: &[&str], todo: Option<&str>) -> Chunk {
        Chunk {
            path: path.into(),
            id: None,
            heading: "H".into(),
            heading_line: 1,
            start_line: 1,
            end_line: 1,
            tags: tags.iter().map(|s| s.to_string()).collect(),
            todo: todo.map(str::to_string),
            priority: None,
            lang: "en-US".into(),
            hash: 0,
            text: "body".into(),
            embed_heading: None,
        }
    }

    #[test]
    fn predicates_are_split_from_free_text() {
        let f = parse_query("tag:work dir:\"03 Literature review\" -tag:draft atom heating");
        assert_eq!(f.tags, vec!["work"]);
        assert_eq!(f.not_tags, vec!["draft"]);
        assert_eq!(f.dirs, vec!["03 Literature review"]);
        assert_eq!(f.text, "atom heating", "only the prose reaches the embedder");
    }

    /// A colon inside an ordinary word is not a predicate.
    #[test]
    fn unknown_keys_and_bare_colons_stay_in_the_text() {
        let f = parse_query("see https://example.com/a ratio 2:1 note:kept rabi");
        assert!(f.is_empty());
        assert_eq!(f.text, "see https://example.com/a ratio 2:1 note:kept rabi");
    }

    #[test]
    fn tags_narrow_and_dirs_widen() {
        let both = chunk_with("a.org", &["work", "urgent"], None);
        let one = chunk_with("a.org", &["work"], None);
        let f = parse_query("tag:work tag:urgent x");
        assert!(f.matches(&both), "all tags must be present");
        assert!(!f.matches(&one));

        let f = parse_query("dir:alpha dir:beta x");
        assert!(f.matches(&chunk_with("alpha/n.org", &[], None)), "any dir may match");
        assert!(f.matches(&chunk_with("beta/n.org", &[], None)));
        assert!(!f.matches(&chunk_with("gamma/n.org", &[], None)));
    }

    #[test]
    fn negation_and_todo_filter() {
        let f = parse_query("-tag:draft x");
        assert!(!f.matches(&chunk_with("a.org", &["draft"], None)));
        assert!(f.matches(&chunk_with("a.org", &["final"], None)));

        let f = parse_query("todo:next x");
        assert!(f.matches(&chunk_with("a.org", &[], Some("NEXT"))), "case-insensitive");
        assert!(!f.matches(&chunk_with("a.org", &[], Some("DONE"))));
        assert!(!f.matches(&chunk_with("a.org", &[], None)));
    }

    /// A leading `-` was stripped from every predicate and read by only one of
    /// them, so `-dir:archive` narrowed **to** the archive and `-todo:DONE`
    /// narrowed to what was done — the opposite of the request, silently.
    #[test]
    fn every_predicate_negates_and_the_sign_is_not_dropped() {
        let f = parse_query("-dir:archive x");
        assert_eq!(f.not_dirs, vec!["archive"], "the sign reaches the right list");
        assert!(f.dirs.is_empty(), "and not the positive one");
        assert!(f.matches(&chunk_with("live/n.org", &[], None)));
        assert!(!f.matches(&chunk_with("archive/n.org", &[], None)));
        // Excluding a parent excludes what is under it.
        assert!(!f.matches(&chunk_with("archive/2024/n.org", &[], None)));

        let f = parse_query("-todo:done x");
        assert_eq!(f.not_todos, vec!["done"]);
        assert!(f.matches(&chunk_with("a.org", &[], Some("TODO"))), "case-insensitive");
        assert!(!f.matches(&chunk_with("a.org", &[], Some("DONE"))));
        assert!(f.matches(&chunk_with("a.org", &[], None)), "no keyword is not DONE");

        // Both directions of the same key, and the quoted form still survives.
        let f = parse_query("dir:\"03 Literature review\" -dir:\"03 Literature review/2023\" x");
        assert_eq!(f.dirs, vec!["03 Literature review"]);
        assert_eq!(f.not_dirs, vec!["03 Literature review/2023"]);
        assert!(f.matches(&chunk_with("03 Literature review/2024/n.org", &[], None)));
        assert!(!f.matches(&chunk_with("03 Literature review/2023/n.org", &[], None)));
    }

    /// A `dir:` is absolute when it starts with `/` or `~`, and relative
    /// otherwise — `expand_file_name`'s rule, and so the one an Emacs user
    /// already has.  The other arrangement, where `./` marks the relative case
    /// and a bare word is absolute, reads backwards and decorates the common
    /// case.
    #[test]
    fn an_absolute_dir_names_the_same_place_as_a_relative_one() {
        let v = scratch("dir-abs");
        fs::create_dir_all(v.join("08 Conferences/2024")).unwrap();
        let root = canonical(&v).unwrap();

        let rel = |q: &str| {
            let mut f = parse_query(q);
            f.relative_to(&root).map(|()| f.dirs)
        };
        // Every spelling of the one directory collapses to the same value, so
        // `under` and the tantivy term see what they always saw.
        for q in [
            "dir:\"08 Conferences\" x",
            "dir:\"./08 Conferences\" x",
            &format!("dir:\"{}/08 Conferences\" x", root.display()),
        ] {
            assert_eq!(rel(q).unwrap(), vec!["08 Conferences"], "for {q}");
        }
        // Nested, and negated by the same route.
        let mut f = parse_query(&format!("-dir:\"{}/08 Conferences/2024\" x", root.display()));
        f.relative_to(&root).unwrap();
        assert_eq!(f.not_dirs, vec!["08 Conferences/2024"]);

        // Outside the vault is an error, not a filter that matches nothing:
        // "nothing matched" and "that is not in this collection" are different
        // answers, and only one of them is true.
        let err = rel("dir:/etc x").unwrap_err().to_string();
        assert!(err.contains("not inside"), "{err}");
        assert!(err.contains("dir:/etc"), "and names what was asked for: {err}");
    }

    /// Issue #2: Emacs reads `\\?\C:\x` as a network path, so every jump to a
    /// hit asked whether the note had changed on disk.
    #[test]
    fn a_windows_path_leaves_without_its_verbatim_prefix() {
        let plain = |s: &str| without_verbatim(s);
        assert_eq!(plain(r"\\?\C:\Users\me\notes").as_deref(), Some(r"C:\Users\me\notes"));
        assert_eq!(plain(r"\\?\UNC\host\share\notes").as_deref(), Some(r"\\host\share\notes"));
        assert_eq!(plain(r"C:\Users\me\notes"), None, "a plain path is not verbatim");
        assert_eq!(plain(r"\\?\Volume{1234}\notes"), None, "no plain form exists");
        assert_eq!(plain("/Users/me/notes"), None);
    }

    #[test]
    fn a_tilde_is_a_home_directory_and_only_the_bare_form() {
        let home = std::env::var("HOME").expect("a home directory");
        assert_eq!(expand_tilde("~"), home);
        assert_eq!(expand_tilde("~/notes"), format!("{home}/notes"));
        // Another user's home needs the password database and was never meant.
        assert_eq!(expand_tilde("~root/x"), "~root/x");
        // Anything else is untouched, tildes inside a name included.
        assert_eq!(expand_tilde("notes/~draft"), "notes/~draft");
        assert_eq!(expand_tilde("/abs"), "/abs");
    }

    /// `dir:03 Lit` must not match `03 Literature review/…`.
    #[test]
    fn dir_matches_whole_components_only() {
        assert!(under("03 Literature review/x.org", "03 Literature review"));
        assert!(under("03 Literature review/2025/x.org", "03 Literature review"));
        assert!(!under("03 Literature review/x.org", "03 Lit"));
        assert!(!under("other/x.org", "03 Literature review"));
    }

    // --------------------------------------------------------------- lexical

    #[test]
    fn ancestor_dirs_names_every_enclosing_directory() {
        assert_eq!(
            ancestor_dirs("03 Literature review/Reviewed in 2025/x.org"),
            vec!["03 Literature review", "03 Literature review/Reviewed in 2025"]
        );
        assert!(ancestor_dirs("top.org").is_empty(), "a note at the root has none");
    }

    /// The lexical index identifies a chunk by (path, ordinal), never by
    /// position: positions shift whenever any earlier note gains or loses a
    /// chunk, and a stored position would then point at the wrong text.
    #[test]
    fn lexical_round_trips_through_a_real_index() {
        let v = scratch("lexical");
        let a = note(&v, "alpha");
        let b = note(&v, "beta");
        let chunks = vec![
            Chunk {
                path: a.clone(),
                id: None,
                heading: "alpha".into(),
                heading_line: 1,
                start_line: 1,
                end_line: 1,
                tags: vec!["physics".into()],
                todo: None,
                priority: None,
                lang: "en-US".into(),
                hash: 0,
                text: "the quick brown fox".into(),
                embed_heading: None,
            },
            Chunk {
                path: b.clone(),
                id: None,
                heading: "beta".into(),
                heading_line: 1,
                start_line: 1,
                end_line: 1,
                tags: vec!["german".into()],
                todo: None,
                priority: None,
                lang: "en-US".into(),
                hash: 0,
                text: "der schnelle braune Fuchs".into(),
                embed_heading: None,
            },
        ];
        let dir = state_dir(&v);
        fs::create_dir_all(&dir).unwrap();
        let an = lexical::Analyzer::widen(None, &chunks, false);
        lexical::sync(&dir, &chunks, &[], true, &an).unwrap();
        assert_eq!(lexical::doc_count(&dir, &an).unwrap(), 2);

        // The hit carries the chunk itself: nothing else has to be loaded to
        // know *which* passage matched, which is what lets the two indexes stand
        // apart.  Not its text — that is stored nowhere and read from the note,
        // so what comes back is where to look rather than what was said.
        let hits = lexical::search(&dir, &parse_query("brown"), 10, true, &an).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].1.path, a, "the hit carries its own chunk");
        assert_eq!(hits[0].1.heading, "alpha");
        assert!(hits[0].1.text.is_empty(), "text is never read back out of the index");

        // A predicate must constrain the lexical side exactly as it does the
        // semantic one, or the two modes disagree about what was searched.
        let hits = lexical::search(&dir, &parse_query("tag:german Fuchs"), 10, true, &an).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].1.path, b);
        let hits = lexical::search(&dir, &parse_query("tag:physics Fuchs"), 10, true, &an).unwrap();
        assert!(hits.is_empty(), "predicate excludes the only textual match");

        // Negation, on the side that has to agree with `Filters::matches`.
        let hits = lexical::search(&dir, &parse_query("-tag:german Fuchs"), 10, true, &an).unwrap();
        assert!(hits.is_empty(), "-tag: removes the note that matched");
        let hits =
            lexical::search(&dir, &parse_query("-tag:physics Fuchs"), 10, true, &an).unwrap();
        assert_eq!(hits.len(), 1, "and leaves the one it does not name");
        assert_eq!(hits[0].1.path, b);

        // **A query of nothing but exclusions.**  tantivy has no implicit
        // universe, so a boolean of `MustNot` alone matched no document — where
        // `Filters::matches` returns everything not excluded.  The two rankings
        // disagreeing about one predicate is the failure this guards.
        let hits = lexical::search(&dir, &parse_query("-tag:german"), 10, true, &an).unwrap();
        assert_eq!(hits.len(), 1, "everything not excluded, not nothing at all");
        assert_eq!(hits[0].1.path, a);
        let hits = lexical::search(&dir, &parse_query("-tag:nobody"), 10, true, &an).unwrap();
        assert_eq!(hits.len(), 2, "excluding what nothing carries excludes nothing");
    }

    #[test]
    fn lexical_sync_replaces_a_changed_note_and_drops_a_deleted_one() {
        let v = scratch("lexical-sync");
        let a = note(&v, "alpha");
        let b = note(&v, "beta");
        let mk = |p: &str, t: &str| Chunk {
            path: p.into(),
            id: None,
            heading: p.into(),
            heading_line: 1,
            start_line: 1,
            end_line: 1,
            tags: vec![],
            todo: None,
            priority: None,
            lang: "en-US".into(),
            hash: 0,
            text: t.into(),
            embed_heading: None,
        };
        let dir = state_dir(&v);
        fs::create_dir_all(&dir).unwrap();
        let chunks = vec![mk(&a, "brown fox"), mk(&b, "brown bear")];
        let an = lexical::Analyzer::widen(None, &chunks, false);
        lexical::sync(&dir, &chunks, &[], true, &an).unwrap();
        assert_eq!(lexical::search(&dir, &parse_query("brown"), 10, true, &an).unwrap().len(), 2);

        // beta changes, alpha is deleted.  Only beta's chunks are passed: a
        // note is replaced by path, so an incremental update never has to hold
        // the notes it is not touching.
        let changed = vec![mk(&b, "crimson bear")];
        let an2 = lexical::Analyzer::widen(Some(&an), &changed, false);
        lexical::sync(&dir, &changed, std::slice::from_ref(&a), false, &an2).unwrap();
        assert!(lexical::search(&dir, &parse_query("brown"), 10, true, &an2).unwrap().is_empty());
        assert_eq!(
            lexical::search(&dir, &parse_query("crimson"), 10, true, &an2).unwrap().len(),
            1
        );
        assert_eq!(lexical::doc_count(&dir, &an2).unwrap(), 1);
    }

    /// The title field holds the note's title only, so a word that is only in
    /// a section heading must reach the body field.
    #[test]
    fn a_word_only_in_a_section_heading_is_found_by_word() {
        let v = scratch("lexical-heading");
        let a = note(&v, "garden");
        let chunk = Chunk {
            path: a.clone(),
            id: None,
            heading: "Garden > Vegetables > Tomatoes".into(),
            heading_line: 3,
            start_line: 4,
            end_line: 4,
            tags: vec![],
            todo: None,
            priority: None,
            lang: "en-US".into(),
            hash: 0,
            text: "Water them daily.".into(),
            embed_heading: None,
        };
        let dir = state_dir(&v);
        fs::create_dir_all(&dir).unwrap();
        let chunks = vec![chunk];
        let an = lexical::Analyzer::widen(None, &chunks, false);
        lexical::sync(&dir, &chunks, &[], true, &an).unwrap();
        for q in ["tomatoes", "vegetables", "garden", "water"] {
            let hits = lexical::search(&dir, &parse_query(q), 10, true, &an).unwrap();
            assert_eq!(hits.len(), 1, "{q} is in the heading path or the text");
        }
    }

    // ------------------------------------------------------------- languages

    #[test]
    fn ltex_magic_comment_is_read() {
        assert_eq!(ltex_language("# ltex: language=de-DE").as_deref(), Some("de-DE"));
        assert_eq!(ltex_language("#ltex: language=fr").as_deref(), Some("fr"));
        assert_eq!(
            ltex_language("# ltex: language=de-DE enabled=false").as_deref(),
            Some("de-DE"),
            "other ltex settings on the line are ignored, not tripped over"
        );
        assert_eq!(ltex_language("# ltex: enabled=false"), None);
        assert_eq!(ltex_language("# just a comment"), None);
        assert_eq!(
            ltex_language("# spell: language=it"),
            None,
            "only ltex's keyword: a custom one would be an annotation serving \
             nothing but this tool, and is recorded nowhere"
        );
    }

    /// ltex applies a magic comment from its own line onward, so a note may
    /// switch part-way; chunks before it keep the configured language.
    ///
    /// Configured rather than default, and deliberately: the default is `auto`
    /// now, which would make this assert on the classifier's opinion of the
    /// single word `alpha`.
    #[test]
    fn language_applies_from_its_line_onward() {
        let cfg = LangConfig::parse("en-US");
        let c = chunk_file(
            Path::new("/v/N.org"),
            "N.org",
            "#+title: T\n* English part\nalpha\n\n# ltex: language=de-DE\n* Deutscher Teil\nbeta\n",
            speaking!(&cfg),
            &Config::default(),
            Target::Lexical,
            &UNSPLIT,
        );
        let by = |n: &str| c.iter().find(|x| x.text.trim() == n).unwrap();
        assert_eq!(by("alpha").lang, "en-US", "the configured default");
        assert_eq!(by("beta").lang, "de-DE");
    }

    /// A declared language the classifier has never heard of is a typo far more
    /// often than a real language, so the note is silently read as something
    /// else — and silence is the problem.  Reported with the line, which is what
    /// makes it fixable rather than merely known.
    #[test]
    fn a_language_nobody_recognises_is_reported_where_it_was_declared() {
        // One language configured, so the fallback is that language rather than
        // whatever the classifier makes of `beta`.
        let cfg = LangConfig::parse("en-US");
        let mut j = Journal::quiet();
        let c = chunk_file(
            Path::new("/v/N.org"),
            "N.org",
            "#+title: T\n* One\nalpha\n\n# ltex: language=klingon\n* Two\nbeta\n",
            Some(&mut Lang { cfg: &cfg, journal: &mut j }),
            &Config::default(),
            Target::Lexical,
            &UNSPLIT,
        );
        // It still indexes, under the vault's default rather than nothing.
        assert_eq!(c.iter().find(|x| x.text.trim() == "beta").unwrap().lang, "en-US");
        let rs = j.drain();
        assert_eq!(rs.len(), 1, "one bad declaration, one remark: {rs:?}");
        assert_eq!(rs[0].kind, "unknown-declared-language");
        assert_eq!(rs[0].path.as_deref(), Some("N.org"));
        assert_eq!(rs[0].line, Some(5), "the line the declaration is on");
        assert!(rs[0].message.contains("klingon"), "names it: {}", rs[0].message);
    }

    /// Told nothing, classify.
    ///
    /// The default was `["en-US"]`, and a list of one means *never classify* —
    /// so every note of a German vault was labelled English, on every run, with
    /// nothing to see. An empty list is the honest answer to being told nothing,
    /// and it is the one that a note can correct by being read.
    #[test]
    fn no_language_configured_means_every_note_is_classified() {
        assert!(Config::default().languages.is_empty(), "the policy asks for no language");
        let cfg = LangConfig::default();
        assert!(cfg.detects(), "so every undeclared note is classified");
        assert_eq!(cfg.undeclared(), LANG_AUTO, "and nothing is asserted before it is");

        // Prose rather than a word: the classifier is reliable on a sentence and
        // guesses on a token, which is what the manual says of it.
        let german = "Die Wörter der deutschen Sprache sind oft sehr lang und \
                      zusammengesetzt, was das Lesen erschwert.";
        let c = chunk_file(
            Path::new("/v/N.org"),
            "N.org",
            &format!("#+title: T\n* Ein Abschnitt\n{german}\n"),
            speaking!(&cfg),
            &Config::default(),
            Target::Lexical,
            &UNSPLIT,
        );
        assert_eq!(c.len(), 1, "one passage: {c:?}");
        assert_eq!(c[0].lang, "de", "read out of the note, not taken from a constant");
    }

    #[test]
    fn the_default_language_is_configurable() {
        let cfg = LangConfig::parse("it-IT");
        let c = chunk_file(
            Path::new("/v/N.org"),
            "N.org",
            "#+title: T\nciao\n",
            speaking!(&cfg),
            &Config::default(),
            Target::Lexical,
            &UNSPLIT,
        );
        assert_eq!(c[0].lang, "it-IT");
    }

    /// The semantic chunker labels a note exactly as the lexical one does.
    ///
    /// `chunk_file` took `None` for the semantic target and so wrote every chunk
    /// with an empty language, which is what made `lang:` unanswerable there.
    /// Asserted against both targets in one test, because the failure this
    /// guards is the two drifting apart — a label that is right for the word
    /// index and empty for the meaning index looks like nothing at all from
    /// either side.
    #[test]
    fn both_targets_label_a_note_with_its_language() {
        let cfg = LangConfig::parse("en-US,de-DE");
        let note = "#+title: Wörter\n* Eins\nDie Wörter der deutschen Sprache sind sehr lang und \
                    diese Notiz ist auf Deutsch geschrieben.\n";
        for target in [Target::Semantic, Target::Lexical] {
            let c = chunk_file(
                Path::new("/v/N.org"),
                "N.org",
                note,
                speaking!(&cfg),
                &Config::default(),
                target,
                &UNSPLIT,
            );
            assert_eq!(c[0].lang, "de-DE", "classified, {target:?}");
        }
        // And a declaration is honoured on both sides, since it is read out of
        // the note rather than guessed at.
        let declared = "# ltex: language=it-IT\n#+title: T\nparole\n";
        for target in [Target::Semantic, Target::Lexical] {
            let c = chunk_file(
                Path::new("/v/N.org"),
                "N.org",
                declared,
                speaking!(&cfg),
                &Config::default(),
                target,
                &UNSPLIT,
            );
            assert_eq!(c[0].lang, "it-IT", "declared, {target:?}");
        }
    }

    #[test]
    fn lang_predicate_matches_at_subtag_boundaries() {
        assert!(lang_matches("de-DE", "de"), "lang:de finds de-DE");
        assert!(lang_matches("de-DE", "de-DE"));
        assert!(lang_matches("de-AT", "de"));
        assert!(!lang_matches("de-DE", "de-AT"));
        assert!(!lang_matches("en-US", "de"));
    }

    /// `lang:` narrows the semantic side too, in both directions.
    ///
    /// It used to be refused there, and rightly: the semantic index wrote
    /// `Chunk::lang` empty, so the predicate could only ever match nothing.  Now
    /// that the field is filled, the invariant that governs every other
    /// predicate applies — a fact both indexes hold must constrain both, or a
    /// comparison between the rankings is one filtered against one that is not.
    ///
    /// Written around `matches` rather than around `cmd_search` because that is
    /// where the semantic narrowing happens; the two directions are separate
    /// assertions because the sign has been dropped on the way to the right list
    /// once before.
    #[test]
    fn lang_narrows_both_rankings() {
        let mut en = chunk_with("b.org", &[], None);
        en.lang = "en-US".into();
        let mut de = chunk_with("c.org", &[], None);
        de.lang = "de-DE".into();

        let f = parse_query("lang:de Wörter");
        assert_eq!(f.langs, vec!["de"]);
        assert_eq!(f.text, "Wörter", "the predicate does not reach the embedder");
        assert!(f.matches(&de), "the regional variant answers the bare subtag");
        assert!(!f.matches(&en), "and the other language is excluded");

        let f = parse_query("-lang:de Wörter");
        assert!(f.matches(&en));
        assert!(!f.matches(&de), "negation must reach the right list");

        // A chunk from a v8 index, where the field was written empty.  It cannot
        // answer either way, which is what `INDEX_VERSION` 9 exists to prevent
        // anybody meeting.
        let mut old = chunk_with("d.org", &[], None);
        old.lang = String::new();
        assert!(!parse_query("lang:en x").matches(&old));
        assert!(parse_query("-lang:en x").matches(&old));
    }

    /// The language list is now part of the **semantic** policy hash as well.
    ///
    /// It was lexical-only, and had to stop being so the moment the semantic
    /// index started recording a language: widening the list otherwise leaves
    /// every unchanged note labelled with the old answer, and `lang:it-IT`
    /// returns nothing with no error and nothing logged.  Folding stays
    /// lexical-only — it picks an analyzer filter, which only that index has.
    #[test]
    fn the_language_list_defines_both_indexes_and_folding_only_one() {
        let a = Config::default();
        let mut b = a.clone();
        b.languages = vec!["en-US".into(), "de-DE".into()];
        for target in [Target::Semantic, Target::Lexical] {
            assert_ne!(a.hash_for(target), b.hash_for(target), "languages moved, {target:?}");
        }

        let mut c = a.clone();
        c.fold_diacritics = !a.fold_diacritics;
        assert_eq!(a.hash_for(Target::Semantic), c.hash_for(Target::Semantic), "folding is not");
        assert_ne!(a.hash_for(Target::Lexical), c.hash_for(Target::Lexical));

        // The order of the list is policy, not an accident: `languages.first()`
        // is the vault's default for a note whose declaration is unknown.  So a
        // reordering is a real change, unlike a reordered `exclude_tagged`.
        let mut d = b.clone();
        d.languages.reverse();
        assert_ne!(b.hash_for(Target::Semantic), d.hash_for(Target::Semantic));
    }

    /// Each chunk is stemmed in its own language, and `lang:` constrains the
    /// lexical side exactly as it constrains the semantic one.
    ///
    /// Regression: `langs` was added to `Filters` and honoured by the semantic
    /// path but never given a clause here, so `lang:en` returned German hits —
    /// the one invariant this project cannot afford to break quietly.
    #[test]
    fn each_language_is_stemmed_in_its_own_field_and_lang_filters_apply() {
        let v = scratch("langs");
        let en = note(&v, "en");
        let de = note(&v, "de");
        let mk = |p: &str, lang: &str, t: &str| Chunk {
            path: p.into(),
            id: None,
            heading: p.into(),
            heading_line: 1,
            start_line: 1,
            end_line: 1,
            tags: vec![],
            todo: None,
            priority: None,
            lang: lang.into(),
            hash: 0,
            text: t.into(),
            embed_heading: None,
        };
        let chunks = vec![
            mk(&en, "en-US", "the damped oscillations of a trapped atom"),
            mk(&de, "de-DE", "Die Wörter der Sprache sind lang"),
        ];
        let dir = state_dir(&v);
        fs::create_dir_all(&dir).unwrap();
        let an = lexical::Analyzer::widen(None, &chunks, false);
        assert_eq!(an.langs, vec!["de", "en"], "derived from the corpus");
        lexical::sync(&dir, &chunks, &[], true, &an).unwrap();

        let hits = |q: &str| lexical::search(&dir, &parse_query(q), 10, true, &an).unwrap().len();
        assert_eq!(hits("oscillation"), 1, "English stemming: singular finds plural");
        assert_eq!(hits("Sprachen"), 1, "German stemming: plural finds singular");
        assert_eq!(hits("lang:de Sprachen"), 1);
        assert_eq!(hits("lang:de-DE Sprachen"), 1, "full code matches");
        assert_eq!(hits("lang:DE-de Sprachen"), 1, "and is case-insensitive");
        assert_eq!(hits("lang:en Sprachen"), 0, "the predicate must exclude it");
        assert_eq!(hits("lang:de oscillation"), 0);
    }

    // ------------------------------------------------------ auto-detection

    #[test]
    fn detect_lang_returns_two_letter_codes() {
        assert_eq!(
            detect_lang("The quick brown fox jumps over the lazy dog again and again", &[]),
            "en"
        );
        assert_eq!(
            detect_lang(
                "Die Wörter der deutschen Sprache sind manchmal sehr lang und kompliziert",
                &[]
            ),
            "de"
        );
        assert_eq!(
            detect_lang(
                "Les élèves de la classe ont étudié la théorie pendant toute la semaine",
                &[]
            ),
            "fr"
        );
    }

    /// The regression that pinned `fasttext` to 0.7: the 0.8 rewrite answered
    /// `ar` at p = 0.999 here.  Multi-line because newlines separate documents
    /// for fastText, and a note classified by its first line alone is the other
    /// way this silently goes wrong.  See docs/fasttext-lid.md.
    #[test]
    fn a_quantized_model_classifies_multi_line_prose() {
        assert_eq!(
            detect_lang(
                "Die Wörter der deutschen Sprache sind manchmal sehr lang\n\
                 und kompliziert, aber man gewöhnt sich daran mit der Zeit.",
                &[]
            ),
            "de"
        );
    }

    #[test]
    fn candidates_confine_the_answer_and_keep_their_own_spelling() {
        // Unrestricted this is Portuguese; the vault says it is written in
        // English and German, so the best allowed language wins instead.
        let prose = "[[attachment:Bildschirmfoto 2024-07-08 um 14.43.48.jpg]]";
        assert_eq!(detect_lang(prose, &[]), "pt");
        assert!(matches!(detect_lang(prose, &["en-US", "de-DE"]).as_str(), "en-US" | "de-DE"));

        // A candidate is matched on its primary subtag but returned as written,
        // so the vault keeps the regional variant it thinks in.
        assert_eq!(
            detect_lang("Die Wörter der deutschen Sprache sind sehr lang", &["en-US", "de-DE"]),
            "de-DE"
        );
    }

    #[test]
    fn the_length_of_the_language_list_decides_the_policy() {
        // One language: no classifier, and it is what undeclared notes get.
        let one = LangConfig::parse("en-US");
        assert!(!one.detects());
        assert_eq!(one.undeclared(), "en-US");
        assert!(one.candidates().is_empty());

        // Several: classify, restricted to them.
        let some = LangConfig::parse("en-US, de-DE");
        assert!(some.detects());
        assert_eq!(some.candidates(), vec!["en-US", "de-DE"]);

        // `auto`: classify, unrestricted.
        let auto = LangConfig::parse("AUTO");
        assert!(auto.detects());
        assert!(auto.candidates().is_empty());

        // A language merely named `autopilot` is not `auto`.
        assert!(!LangConfig::parse("autopilot").detects());
    }

    #[test]
    fn auto_classifies_a_note_from_its_prose() {
        let cfg = LangConfig::parse("auto");
        let de = chunk_file(
            Path::new("/v/de.org"),
            "de.org",
            "#+title: Notiz\n* Abschnitt\nDie Wörter der deutschen Sprache sind manchmal sehr lang\n",
            speaking!(&cfg),
            &Config::default(),
            Target::Lexical,
                &UNSPLIT,
);
        assert_eq!(de[0].lang, "de");
        let en = chunk_file(
            Path::new("/v/en.org"),
            "en.org",
            "#+title: Note\n* Section\nThe damped oscillations of a trapped atom in the tweezer\n",
            speaking!(&cfg),
            &Config::default(),
            Target::Lexical,
            &UNSPLIT,
        );
        assert_eq!(en[0].lang, "en");
    }

    /// An explicit declaration always beats the classifier — otherwise a note
    /// could not correct a wrong guess.
    #[test]
    fn an_explicit_language_wins_over_auto() {
        let cfg = LangConfig::parse("auto");
        let c = chunk_file(
            Path::new("/v/n.org"),
            "n.org",
            "#+title: N\n* One\nThe damped oscillations of a trapped atom in the tweezer\n\n             # ltex: language=it-IT\n* Two\nThe text here is still English but declared Italian\n",
            speaking!(&cfg),
            &Config::default(),
            Target::Lexical,
                &UNSPLIT,
);
        let by = |n: &str| c.iter().find(|x| x.text.contains(n)).unwrap();
        assert_eq!(by("damped").lang, "en", "classified");
        assert_eq!(by("declared").lang, "it-IT", "declared, and not overruled");
    }

    #[test]
    fn an_explicit_language_wins_even_from_outside_the_candidate_set() {
        // The vault says it is written in English and German.  A note that
        // declares Italian is Italian: the list constrains what the classifier
        // may guess, never what a note states about itself.
        let cfg = LangConfig::parse("en-US,de-DE");
        let c = chunk_file(
            Path::new("/v/n.org"),
            "n.org",
            "#+title: N\n* One\nThe damped oscillations of a trapped atom in the tweezer\n\n# ltex: language=it-IT\n* Two\nQuesto paragrafo dichiara la propria lingua\n",
            speaking!(&cfg),
            &Config::default(),
            Target::Lexical,
                &UNSPLIT,
);
        let by = |n: &str| c.iter().find(|x| x.text.contains(n)).unwrap();
        assert_eq!(by("damped").lang, "en-US", "classified, from the candidates");
        assert_eq!(by("dichiara").lang, "it-IT", "declared, outside the candidates");
    }

    #[test]
    fn one_language_classifies_nothing_but_still_honours_a_declaration() {
        let cfg = LangConfig::parse("en-US");
        assert!(!cfg.detects(), "a single language must not run the classifier");
        let c = chunk_file(
            Path::new("/v/n.org"),
            "n.org",
            "#+title: N\n* One\nPlain English body text here\n\n# ltex: language=de-DE\n* Two\nDieser Abschnitt ist auf Deutsch geschrieben\n",
            speaking!(&cfg),
            &Config::default(),
            Target::Lexical,
                &UNSPLIT,
);
        let by = |n: &str| c.iter().find(|x| x.text.contains(n)).unwrap();
        assert_eq!(by("Plain").lang, "en-US");
        assert_eq!(by("Abschnitt").lang, "de-DE");
    }

    #[test]
    fn a_declaration_the_classifier_does_not_know_falls_back_to_the_default() {
        // `klingon` is a typo far more often than a language, and honouring it
        // would file the chunk under a language nothing ever searches.  The
        // first configured language is the vault's default and takes over.
        let body =
            "#+title: N\n* One\n# ltex: language=klingon\nBody text under a bogus declaration\n";
        let listed = chunk_file(
            Path::new("/v/n.org"),
            "n.org",
            body,
            speaking!(&LangConfig::parse("de-DE,en-US")),
            &Config::default(),
            Target::Lexical,
            &UNSPLIT,
        );
        assert_eq!(listed[0].lang, "de-DE", "first configured language wins");

        let single = chunk_file(
            Path::new("/v/n.org"),
            "n.org",
            body,
            speaking!(&LangConfig::parse("en-US")),
            &Config::default(),
            Target::Lexical,
            &UNSPLIT,
        );
        assert_eq!(single[0].lang, "en-US");

        // Under `auto` there is no configured default, so it is classified.
        let auto = chunk_file(
            Path::new("/v/n.org"),
            "n.org",
            body,
            speaking!(&LangConfig::parse("auto")),
            &Config::default(),
            Target::Lexical,
            &UNSPLIT,
        );
        assert_eq!(auto[0].lang, "en");
    }
}

#[cfg(test)]
mod prefix_check {
    use super::*;

    const PASSAGES: [&str; 6] = [
        "Atoms escape the optical tweezer when the trap depth drops below the recoil energy.",
        "Die Woerter der deutschen Sprache sind manchmal sehr lang und zusammengesetzt.",
        "La pasta va cotta in acqua salata per circa otto minuti.",
        "Rabi oscillations between two hyperfine ground states are driven by a microwave field.",
        "Der Zug faehrt jeden Morgen um sieben Uhr vom Hauptbahnhof ab.",
        "Compiling the kernel requires a working C toolchain and about two gigabytes of disk.",
    ];
    /// (query, index of the passage that should win)
    const QUERIES: [(&str, usize); 5] = [
        ("why do atoms get lost from the trap", 0),
        ("how long should I boil pasta", 2),
        ("driving transitions with microwaves", 3),
        ("wann faehrt der Zug ab", 4),
        ("building software from source", 5),
    ];

    fn score(which: EmbeddingModel, q_prefix: &str, p_prefix: &str) -> (usize, f32) {
        let mut model = model_with(which, None, false).unwrap();
        let docs: Vec<String> = PASSAGES.iter().map(|p| format!("{p_prefix}{p}")).collect();
        let mut dv = model.embed(&docs, None).unwrap();
        dv.iter_mut().for_each(|v| normalize(v));
        let (mut hits, mut margin) = (0usize, 0.0f32);
        for (q, want) in QUERIES {
            let mut qv = model.embed(&[format!("{q_prefix}{q}")], None).unwrap();
            normalize(&mut qv[0]);
            let mut s: Vec<(f32, usize)> = dv
                .iter()
                .enumerate()
                .map(|(i, d)| (d.iter().zip(qv[0].iter()).map(|(a, b)| a * b).sum::<f32>(), i))
                .collect();
            s.sort_by(|a, b| b.0.total_cmp(&a.0));
            if s[0].1 == want {
                hits += 1;
            }
            // How far the intended passage sits above the best distractor.
            let got = s.iter().find(|(_, i)| *i == want).unwrap().0;
            let best_other = s.iter().find(|(_, i)| *i != want).unwrap().0;
            margin += got - best_other;
        }
        (hits, margin / QUERIES.len() as f32)
    }

    #[test]
    #[ignore]
    fn prefixes_earn_their_place() {
        // Only models already in the cache: this must not quietly pull gigabytes.
        let cached: Vec<String> = fs::read_dir(cache_dir())
            .map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect())
            .unwrap_or_default();
        for m in MODELS {
            let code = TextEmbedding::list_supported_models()
                .into_iter()
                .find(|i| i.model == m.which)
                .map(|i| i.model_code.replace('/', "--"))
                .unwrap_or_default();
            if !cached.iter().any(|c| c == &format!("models--{code}")) {
                println!("{:<14} not cached, skipped", m.name);
                continue;
            }
            let with = score(m.which.clone(), m.query, m.passage);
            let without = score(m.which.clone(), "", "");
            println!(
                "{:<14} prefixed {}/{} margin {:+.3}   bare {}/{} margin {:+.3}",
                m.name,
                with.0,
                QUERIES.len(),
                with.1,
                without.0,
                QUERIES.len(),
                without.1
            );
        }
    }
}
