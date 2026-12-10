//! Bootstrap benchmark: how long does it take to get to a usable state
//! from a stream, with and without the sidecars?
//!
//! ```text
//! cargo run --release --example bench_bootstrap --features index -- [OPTIONS] [STREAM]
//!
//!   STREAM          an existing stream to measure. It is COPIED first (to
//!                   `--dir`, or a temporary directory): the file you name is
//!                   only read, never written, and no sidecar is left next
//!                   to it. If its last line is torn (no final newline), the
//!                   copy gets one, so appended lines start a line of their
//!                   own. Without it, a stream is generated.
//!   --dir PATH      the directory the copy (`bench.stream`) and its sidecars
//!                   go to, created if missing and kept afterwards (default:
//!                   a temporary directory, removed afterwards). Put it on
//!                   the disk you want to measure.
//!   --facts N       facts to generate (default 50000)
//!   --entities N    entities to spread them over (default 5000)
//!   --append N      facts appended before the incremental rows (default 100)
//!   --reads N       entities read through the EntityIndex (default 100)
//!   --opaque        read a generated stream with a value type that knows no
//!                   attribute (as for an existing stream, see below)
//! ```
//!
//! It prints one table: a full scan; `EntityIndex` cold build, warm open
//! and per-entity reads; `Checkpointed<Aggregates<..>>` and
//! `Checkpointed<LiveView<..>>` cold build, warm open and the incremental
//! open after appending N facts. Each row is timed once (`Instant`), so run
//! it a few times; on a Raspberry Pi, pass `--dir` on the same disk as the
//! production log (the default temporary directory may be in RAM). The
//! warm and incremental rows note how the sidecar was opened, and the run
//! fails if one was rebuilt instead of resumed.
//!
//! # Your own stream
//!
//! The benchmark does not know your types. Entities are read by their JSON
//! text (any entity works), and an existing stream is read with
//! [`Opaque`], a value type that knows no attribute, so every attribute is
//! an unknown attribute (`Attr::Unknown`). The scan, the entity index and
//! the cold builds cost about what they cost with your types. The warm
//! opens do not: a checkpoint records every line it read as an unknown
//! attribute and decodes those lines again on its first update after a
//! load, to notice a variant your value type has since learned (ADR-007,
//! decision 2). With `Opaque` that is every line, so the warm rows are a
//! worst case (compare a generated stream with and without `--opaque`).
//! For real numbers, replace `Opaque` in `main` with your value type (it
//! needs `Serialize`, `Deserialize`, `Clone`, `Eq`, `SchemaVersion` and a
//! `RefSchema<AnyEntity>` with no refs), or your entity type for
//! `AnyEntity`.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use stainless_facts::index::{Aggregates, CheckpointId, Checkpointed, EntityIndex, Opened, Update};
use stainless_facts::{
    Attr, AttrKey, AttrRule, FactAggregator, FactStreamReader, FoldPolicy, LiveView, RefKind,
    RefSchema, SchemaVersion,
};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Any entity, kept as its JSON text.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct AnyEntity(String);

impl Serialize for AnyEntity {
    fn serialize<Ser: Serializer>(&self, serializer: Ser) -> Result<Ser::Ok, Ser::Error> {
        let value: serde_json::Value =
            serde_json::from_str(&self.0).map_err(serde::ser::Error::custom)?;
        value.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for AnyEntity {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        serde_json::Value::deserialize(deserializer).map(|v| AnyEntity(v.to_string()))
    }
}

/// A value type that knows no attribute: every attribute is unknown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
enum Opaque {}

impl SchemaVersion for Opaque {}

impl RefSchema<AnyEntity> for Opaque {
    type Attr = ();
    const REF_TAGS: &'static [&'static str] = &[];
    fn ref_target(&self) -> Option<((), &AnyEntity)> {
        match *self {}
    }
    fn kind((): ()) -> RefKind {
        RefKind::Ref
    }
}

/// The value type of the generated stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", content = "v")]
enum Music {
    Tag(String),
    Bpm(u16),
    Play(String),
    Title(String),
}

impl SchemaVersion for Music {}

impl RefSchema<AnyEntity> for Music {
    type Attr = ();
    const REF_TAGS: &'static [&'static str] = &[];
    fn ref_target(&self) -> Option<((), &AnyEntity)> {
        None
    }
    fn kind((): ()) -> RefKind {
        RefKind::Ref
    }
}

type E = AnyEntity;
type S = serde_json::Value;

/// A small aggregator: asserts and retracts seen per entity.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Lines {
    asserts: u64,
    retracts: u64,
}

impl<V> FactAggregator<E, V, S> for Lines {
    fn assert(&mut self, _: &V, _: &S) {
        self.asserts += 1;
    }
    fn retract(&mut self, _: &V, _: &S) {
        self.retracts += 1;
    }
    fn assert_unknown(&mut self, _: &str, _: &serde_json::Value, _: &S) {
        self.asserts += 1;
    }
    fn retract_unknown(&mut self, _: &str, _: &serde_json::Value, _: &S) {
        self.retracts += 1;
    }
}

/// The `LiveView`'s name and its policy: absorb nothing, `Latest` for
/// every attribute. `A` is the value type's `RefSchema::Attr`.
fn live_config<A>() -> (CheckpointId, FoldPolicy<A>) {
    let rule = |_: &AttrKey<()>| AttrRule::default();
    (
        CheckpointId::new("bench-live", 1).expect("a safe name"),
        FoldPolicy::new().rule(rule),
    )
}

fn aggregates_id() -> CheckpointId {
    CheckpointId::new("bench-aggregates", 1).expect("a safe name")
}

struct Options {
    stream: Option<PathBuf>,
    dir: Option<PathBuf>,
    facts: usize,
    entities: usize,
    append: usize,
    reads: usize,
    opaque: bool,
}

fn options() -> Result<Options, String> {
    let mut options = Options {
        stream: None,
        dir: None,
        facts: 50_000,
        entities: 5_000,
        append: 100,
        reads: 100,
        opaque: false,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut number = |name: &str| -> Result<usize, String> {
            args.next()
                .and_then(|n| n.parse().ok())
                .ok_or(format!("{name} takes a number"))
        };
        match arg.as_str() {
            "--facts" => options.facts = number("--facts")?,
            "--entities" => options.entities = number("--entities")?.max(1),
            "--append" => options.append = number("--append")?,
            "--reads" => options.reads = number("--reads")?,
            "--opaque" => options.opaque = true,
            "--dir" => {
                let dir = args.next().ok_or("--dir takes a path")?;
                options.dir = Some(PathBuf::from(dir));
            }
            "-h" | "--help" => return Err(String::new()),
            path if !path.starts_with("--") && options.stream.is_none() => {
                options.stream = Some(PathBuf::from(path));
            }
            other => return Err(format!("unexpected argument {other}")),
        }
    }
    Ok(options)
}

/// One generated line: tags, BPMs, plays, titles and tag retracts over
/// `entities`, each entity getting every kind in turn.
fn line(i: usize, entities: usize) -> String {
    let entity = i % entities;
    let round = i / entities;
    let at = format!(
        "2024-01-{:02}T{:02}:{:02}:{:02}Z",
        1 + (i / 86_400) % 28,
        (i / 3600) % 24,
        (i / 60) % 60,
        i % 60
    );
    let (attr, op) = match (round + entity) % 10 {
        0..=3 => (
            format!(r#"{{"t":"Tag","v":"tag-{}"}}"#, round % 3),
            "Assert",
        ),
        4 | 5 => (format!(r#"{{"t":"Bpm","v":{}}}"#, 60 + i % 120), "Assert"),
        6 | 7 => (format!(r#"{{"t":"Play","v":"{i:016x}"}}"#), "Assert"),
        8 => (
            format!(r#"{{"t":"Title","v":"Track number {entity}"}}"#),
            "Assert",
        ),
        _ => (r#"{"t":"Tag","v":"tag-0"}"#.to_owned(), "Retract"),
    };
    format!(r#"["track-{entity}",{attr},"{at}","scanner/file@1.0","{op}"]"#) + "\n"
}

fn append_lines(path: &Path, from: usize, count: usize, entities: usize) -> std::io::Result<()> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    let mut out = std::io::BufWriter::new(file);
    for i in from..from + count {
        out.write_all(line(i, entities).as_bytes())?;
    }
    out.flush()
}

fn time<T>(f: impl FnOnce() -> T) -> (T, Duration) {
    let start = Instant::now();
    let result = f();
    (result, start.elapsed())
}

#[derive(Default)]
struct Table(Vec<(String, Duration, String)>);

impl Table {
    fn row(&mut self, name: &str, took: Duration, note: impl Into<String>) {
        self.0.push((name.to_owned(), took, note.into()));
    }

    fn print(&self) {
        println!("{:<44} {:>12}  note", "step", "ms");
        println!("{}", "-".repeat(80));
        for (name, took, note) in &self.0 {
            println!("{name:<44} {:>12.3}  {note}", took.as_secs_f64() * 1000.0);
        }
    }
}

fn remove(path: &Path) {
    let _ = std::fs::remove_file(path);
}

type Outcome<T> = Result<T, Box<dyn std::error::Error>>;

/// The note for a warm or incremental row: how many lines the resumed
/// sidecar read. An error if it was rebuilt rather than resumed, which
/// would time a cold build.
fn resumed(what: &str, opened: &Opened) -> Outcome<String> {
    match opened {
        Opened::Updated {
            update: Update::Extended {
                indexed, skipped, ..
            },
            ..
        } => Ok(format!("resumed: {indexed} lines read, {skipped} skipped")),
        other => Err(format!("{what}: expected a resumed sidecar, got {other:?}").into()),
    }
}

/// Copy `source` to `path`, writable whatever the source's mode, ending
/// with a newline: a torn last line gets one, so that appended lines
/// start a line of their own.
fn copy_stream(source: &Path, path: &Path) -> Outcome<()> {
    // A new file, not `fs::copy`, which would copy a read-only mode.
    let mut out = std::fs::File::create(path)?;
    let copied = std::io::copy(&mut std::fs::File::open(source)?, &mut out)?;
    let mut last = *b"\n";
    if copied > 0 {
        let mut copy = std::fs::File::open(path)?;
        copy.seek(SeekFrom::End(-1))?;
        copy.read_exact(&mut last)?;
    }
    if last[0] != b'\n' {
        println!("the last line is torn (no final newline): the copy gets one");
        out.write_all(b"\n")?;
    }
    Ok(())
}

/// Every row of the table, reading the stream at `path` with value type
/// `V`.
fn run<V>(path: &Path, options: &Options) -> Outcome<()>
where
    V: Serialize + DeserializeOwned + SchemaVersion + Eq + Clone + RefSchema<E>,
{
    type CpAggregates<V> = Checkpointed<Aggregates<E, Lines>, E, V, S>;
    type CpLive<V> = Checkpointed<LiveView<E, V, S>, E, V, S>;
    let mut table = Table::default();

    // A full scan: what re-reading the stream from the start costs.
    let (scanned, took) = time(|| -> Outcome<(usize, usize)> {
        let (mut read, mut rejected) = (0, 0);
        for fact in FactStreamReader::<E, Attr<V>, S>::open(path)? {
            match fact {
                Ok(_) => read += 1,
                Err(_) => rejected += 1,
            }
        }
        Ok((read, rejected))
    });
    let (read, rejected) = scanned?;
    table.row(
        "full scan (FactStreamReader)",
        took,
        format!("{read} facts, {rejected} rejected"),
    );

    // EntityIndex: per-entity reads without a scan.
    remove(&EntityIndex::<E>::sidecar_path(path));
    let (opened, took) = time(|| EntityIndex::<E>::open_or_build(path));
    let (index, _) = opened?;
    table.row(
        "EntityIndex open_or_build, cold",
        took,
        format!("{} entities", index.entities().len()),
    );
    let (opened, took) = time(|| EntityIndex::<E>::open_or_build(path));
    let (index, how) = opened?;
    table.row(
        "EntityIndex open_or_build, warm",
        took,
        resumed("EntityIndex, warm", &how)?,
    );
    let step = (index.entities().len() / options.reads.max(1)).max(1);
    let sample: Vec<E> = index
        .entities()
        .step_by(step)
        .take(options.reads)
        .cloned()
        .collect();
    let (lines, took) = time(|| -> Outcome<usize> {
        let mut lines = 0;
        for entity in &sample {
            lines += index.read::<Attr<V>, S, _>(path, entity)?.len();
        }
        Ok(lines)
    });
    let lines = lines?;
    let per = took / u32::try_from(sample.len().max(1)).unwrap_or(u32::MAX);
    table.row(
        "EntityIndex read, one entity (mean)",
        per,
        format!("{} entities, {lines} lines in all", sample.len()),
    );

    // Checkpointed projections: cold, warm, then after an append.
    let aggregates_path = CpAggregates::<V>::checkpoint_path(path, &aggregates_id())?;
    let live_path = CpLive::<V>::checkpoint_path(path, &live_config())?;
    remove(&aggregates_path);
    remove(&live_path);
    let (opened, took) = time(|| CpAggregates::<V>::open_or_build(path, aggregates_id()));
    let (built, _) = opened?;
    table.row(
        "Checkpointed<Aggregates> open_or_build, cold",
        took,
        format!("{} entities", built.get().len()),
    );
    let (opened, took) = time(|| CpAggregates::<V>::open_or_build(path, aggregates_id()));
    let (_, how) = opened?;
    table.row(
        "Checkpointed<Aggregates> open_or_build, warm",
        took,
        resumed("Aggregates, warm", &how)?,
    );
    let (opened, took) = time(|| CpLive::<V>::open_or_build(path, live_config()));
    let (live, _) = opened?;
    table.row(
        "Checkpointed<LiveView> open_or_build, cold",
        took,
        format!("{} live entities", live.get().entities().count()),
    );
    let (opened, took) = time(|| CpLive::<V>::open_or_build(path, live_config()));
    let (_, how) = opened?;
    table.row(
        "Checkpointed<LiveView> open_or_build, warm",
        took,
        resumed("LiveView, warm", &how)?,
    );

    append_lines(
        path,
        options.facts.max(read),
        options.append,
        options.entities,
    )?;
    let note = |how: String| format!("after appending {} facts, {how}", options.append);
    let (opened, took) = time(|| EntityIndex::<E>::open_or_build(path));
    let (_, how) = opened?;
    table.row(
        "EntityIndex open_or_build, incremental",
        took,
        note(resumed("EntityIndex, incremental", &how)?),
    );
    let (opened, took) = time(|| CpAggregates::<V>::open_or_build(path, aggregates_id()));
    let (_, how) = opened?;
    table.row(
        "Checkpointed<Aggregates> open, incremental",
        took,
        note(resumed("Aggregates, incremental", &how)?),
    );
    let (opened, took) = time(|| CpLive::<V>::open_or_build(path, live_config()));
    let (_, how) = opened?;
    table.row(
        "Checkpointed<LiveView> open, incremental",
        took,
        note(resumed("LiveView, incremental", &how)?),
    );

    let size = |p: &Path| std::fs::metadata(p).map_or(0, |m| m.len()) as f64 / 1024.0;
    table.print();
    println!(
        "\nsidecars: .entities {:.0} KiB, aggregates {:.0} KiB, live view {:.0} KiB",
        size(&EntityIndex::<E>::sidecar_path(path)),
        size(&aggregates_path),
        size(&live_path)
    );
    Ok(())
}

fn main() -> Outcome<()> {
    let options = match options() {
        Ok(options) => options,
        Err(message) => {
            eprintln!("{message}");
            eprintln!(
                "usage: bench_bootstrap [--facts N] [--entities N] [--append N] [--reads N] \
                 [--opaque] [--dir PATH] [STREAM]"
            );
            std::process::exit(2);
        }
    };
    // Removed when dropped, at the end of `main`; unused with `--dir`.
    let temporary = tempfile::tempdir()?;
    let dir = match &options.dir {
        Some(dir) => {
            std::fs::create_dir_all(dir)?;
            println!("directory: {} (kept)", dir.display());
            dir.clone()
        }
        None => temporary.path().to_owned(),
    };
    let path = dir.join("bench.stream");
    if let Some(source) = &options.stream {
        if path.exists() && std::fs::canonicalize(source)? == std::fs::canonicalize(&path)? {
            return Err(format!(
                "{} would be overwritten by its copy: pick another --dir",
                source.display()
            )
            .into());
        }
    }
    // Start clean: a generated stream is appended to.
    remove(&path);
    let opaque = match &options.stream {
        Some(source) => {
            copy_stream(source, &path)?;
            println!("stream: a copy of {}", source.display());
            true
        }
        None => {
            append_lines(&path, 0, options.facts, options.entities)?;
            println!(
                "stream: generated, {} facts over {} entities",
                options.facts, options.entities
            );
            options.opaque
        }
    };
    let bytes = std::fs::metadata(&path)?.len();
    println!("size: {:.1} MiB", bytes as f64 / (1024.0 * 1024.0));
    if opaque {
        // Replace `Opaque` with your value type for real warm-open numbers.
        println!("value type: Opaque (every attribute unknown; warm opens are a worst case)\n");
        run::<Opaque>(&path, &options)
    } else {
        println!("value type: Music (every attribute known)\n");
        run::<Music>(&path, &options)
    }
}
