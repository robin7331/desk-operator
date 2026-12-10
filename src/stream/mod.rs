//! Streams: live data a device delivers until it is stopped (`desk stream`).
//!
//! The second kind of the sink from captures (`crate::capture`): a source (a driver, through a
//! host function) fills a **stream sink**, and the daemon fans its blocks out to subscribers. The
//! core never looks inside the bytes:
//!
//! * The driver describes the data once, before the first byte ([`StreamOutput::describe`]).
//!   `logic` is the well-known content: its description gives `unit_size` (bytes per sample),
//!   `samplerate` and `channels` (names in bit order, the first is bit 0). `mjpeg` is the other
//!   well-known content: its units are whole JPEG images of varying size (`width`, `height`,
//!   optional `fps`), one per block. Any other content is declared by the model and opaque;
//!   `unit_size` (default 1) aligns its blocks.
//! * Bytes are cut into blocks of up to [`BLOCK_MAX`] on unit boundaries. A block goes out when it
//!   is full or [`FLUSH_AFTER`] after its first byte, so low rates stay live. Every block has its
//!   sequence number and the offset of its first unit since the start. A framed content
//!   (`mjpeg`) has no cutting: each write is one unit and goes out as one block at once (up to
//!   [`FRAME_MAX`]).
//! * A [`Fanout`] queues the blocks (shared, never copied) per subscriber. A slow subscriber loses
//!   whole blocks, oldest first, and counts them; it never slows the source or the others.
//! * A framed stream can be **frozen** ([`StreamOutput::freeze`], opt-in through a host function
//!   such as `ctx.video.freeze`): its last unit is held. The source keeps writing (its units are
//!   discarded, and they keep the stall timeout away), and the held unit goes out again every
//!   [`FREEZE_REPEAT`] (or at the stream's own rate when that is lower) as a new block, so
//!   subscribers, late joiners and readers that skip blocks all see it. Unfreezing passes the
//!   source's next unit on at once. The state lives in the sink: it ends with the stream.

pub mod frame;

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Map, Value};
use tokio::sync::Notify;

use crate::capture::Cancel;
use crate::error::{DeskError, Result};

/// The well-known content of a logic analyzer's samples.
pub const LOGIC: &str = "logic";
/// The well-known content of a camera's live images: one whole JPEG per unit and block.
pub const MJPEG: &str = "mjpeg";
/// The largest unit of a framed content (one JPEG image).
pub const FRAME_MAX: usize = 32 << 20;
/// The largest block (1 MiB).
pub const BLOCK_MAX: usize = 1 << 20;
/// A block goes out at the latest this long after its first byte.
pub const FLUSH_AFTER: Duration = Duration::from_millis(5);
/// How often a frozen stream sends its held unit again (at most: a stream described with a lower
/// `fps` repeats at that rate).
pub const FREEZE_REPEAT: Duration = Duration::from_millis(100);
/// A source that sends nothing for this long ends the stream with `timeout`
/// (`$DESK_STREAM_STALL` overrides it, for tests).
pub const STALL: Duration = Duration::from_secs(10);
/// What one subscriber may have queued before it loses the oldest blocks.
pub const QUEUE_BYTES: usize = 64 << 20;
/// The same in blocks (low rates make small blocks).
pub const QUEUE_BLOCKS: usize = 4096;
/// The largest `unit_size` of a content other than `logic`.
const UNIT_MAX: u64 = 4096;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The stall timeout: `$DESK_STREAM_STALL` (a duration, for tests), else [`STALL`].
pub fn stall_timeout() -> Duration {
    std::env::var("DESK_STREAM_STALL")
        .ok()
        .and_then(|s| humantime::parse_duration(s.trim()).ok())
        .filter(|d| !d.is_zero())
        .unwrap_or(STALL)
}

/// What one subscriber may have queued: `$DESK_STREAM_QUEUE` (a size, for tests), else
/// [`QUEUE_BYTES`].
pub fn queue_bytes() -> usize {
    std::env::var("DESK_STREAM_QUEUE")
        .ok()
        .and_then(|s| crate::capture::parse_size(&s).ok())
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(QUEUE_BYTES)
}

// ---------------------------------------------------------------------------------------------
// The description

/// What the driver said about its data, checked.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Description {
    /// Bytes per unit (a sample for `logic`); blocks hold whole units.
    pub unit_size: u32,
    /// `logic`: samples per second.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub samplerate: Option<f64>,
    /// `logic`: channel names in bit order (the first is bit 0).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channels: Option<Vec<String>>,
    /// `mjpeg`: the images' size in pixels.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// `mjpeg`: frames per second, when the driver knows it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fps: Option<f64>,
    /// Units of varying size, one per write and block (`mjpeg`); `unit_size` doesn't apply.
    #[serde(skip)]
    pub framed: bool,
    /// Everything else the driver said, untouched.
    pub meta: Map<String, Value>,
}

/// A size in pixels from a description: a whole number from 1 to 65535.
fn pixels(raw: &mut Map<String, Value>, key: &str) -> std::result::Result<u32, String> {
    match raw.remove(key) {
        Some(v) => match v.as_u64() {
            Some(n) if (1..=65535).contains(&n) => Ok(n as u32),
            _ => Err(format!(
                "`{key}` must be a whole number of pixels from 1 to 65535, got {v}"
            )),
        },
        None => Err(format!(
            "an `mjpeg` stream needs `{key}` (pixels of each image)"
        )),
    }
}

impl Description {
    /// Check a driver's description of `content`.
    pub fn parse(content: &str, mut raw: Map<String, Value>) -> std::result::Result<Self, String> {
        let unit = raw.remove("unit_size");
        let logic = content == LOGIC;
        if content == MJPEG {
            if unit.is_some() {
                return Err(
                    "an `mjpeg` stream has no `unit_size`: each unit is one whole JPEG image"
                        .into(),
                );
            }
            let width = pixels(&mut raw, "width")?;
            let height = pixels(&mut raw, "height")?;
            let fps = match raw.remove("fps") {
                None | Some(Value::Null) => None,
                Some(v) => match v.as_f64() {
                    Some(f) if f > 0.0 && f.is_finite() => Some(f),
                    _ => return Err(format!("`fps` must be a number above 0, got {v}")),
                },
            };
            return Ok(Description {
                unit_size: 1,
                samplerate: None,
                channels: None,
                width: Some(width),
                height: Some(height),
                fps,
                framed: true,
                meta: raw,
            });
        }
        let unit_size = match unit {
            None if logic => {
                return Err("a `logic` stream needs `unit_size` (bytes per sample, 1 to 8)".into());
            }
            None => 1,
            Some(v) => {
                let max = if logic { 8 } else { UNIT_MAX };
                match v.as_u64() {
                    Some(n) if (1..=max).contains(&n) => n as u32,
                    _ => {
                        return Err(format!(
                            "`unit_size` must be a whole number from 1 to {max}, got {v}"
                        ));
                    }
                }
            }
        };
        let (mut samplerate, mut channels) = (None, None);
        if logic {
            samplerate = match raw.remove("samplerate") {
                Some(Value::Number(n)) if n.as_f64().is_some_and(|f| f > 0.0 && f.is_finite()) => {
                    n.as_f64()
                }
                Some(v) => return Err(format!("`samplerate` must be a number above 0, got {v}")),
                None => {
                    return Err("a `logic` stream needs `samplerate` (samples per second)".into());
                }
            };
            let names: Vec<String> = match raw.remove("channels") {
                Some(Value::Array(a)) => a
                    .into_iter()
                    .map(|c| match c {
                        Value::String(s)
                            if !s.is_empty()
                                && s.len() <= 64
                                && !s.chars().any(char::is_control) =>
                        {
                            Ok(s)
                        }
                        other => Err(format!("`channels` lists names like \"D0\", not {other}")),
                    })
                    .collect::<std::result::Result<_, _>>()?,
                Some(v) => {
                    return Err(format!(
                        "`channels` must be a list of names in bit order, like {{ \"D0\", \"D1\" }}, got {v}"
                    ));
                }
                None => {
                    return Err(
                        "a `logic` stream needs `channels` (names in bit order: the first is bit 0)"
                            .into(),
                    );
                }
            };
            if names.is_empty() {
                return Err("`channels` is empty".into());
            }
            if names.len() > unit_size as usize * 8 {
                return Err(format!(
                    "{} channels don't fit in {unit_size} byte(s) per sample (at most {})",
                    names.len(),
                    unit_size * 8
                ));
            }
            channels = Some(names);
        }
        Ok(Description {
            unit_size,
            samplerate,
            channels,
            width: None,
            height: None,
            fps: None,
            framed: false,
            meta: raw,
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Blocks and the fan-out

/// Bytes of whole units, shared by every subscriber.
#[derive(Debug)]
pub struct Block {
    pub seq: u64,
    /// The first unit's number since the start.
    pub offset: u64,
    pub data: Vec<u8>,
}

/// The end of a stream as a subscriber sees it.
#[derive(Debug, Clone)]
pub struct End {
    /// The next block's `seq` and `offset`.
    pub seq: u64,
    pub offset: u64,
    /// The end frame's payload: `{ ok, data }` or `{ ok: false, error, exit }`.
    pub envelope: Arc<Vec<u8>>,
}

/// What a subscriber gets next.
#[derive(Debug)]
pub enum Item {
    /// A block, and how many this subscriber lost so far.
    Block(Arc<Block>, u64),
    End(End, u64),
}

#[derive(Debug, Default)]
struct QueueState {
    blocks: VecDeque<Arc<Block>>,
    bytes: usize,
    dropped: u64,
    end: Option<End>,
}

#[derive(Debug, Default)]
struct Queue {
    state: Mutex<QueueState>,
    ready: Notify,
}

/// Every subscriber of one stream and its queue.
#[derive(Debug)]
pub struct Fanout {
    subs: Mutex<HashMap<u64, Arc<Queue>>>,
    next: AtomicU64,
    max_bytes: usize,
    max_blocks: usize,
    /// A subscriber left.
    pub left: Notify,
}

impl Default for Fanout {
    fn default() -> Self {
        Fanout::with_bounds(QUEUE_BYTES, QUEUE_BLOCKS)
    }
}

impl Fanout {
    pub fn with_bounds(max_bytes: usize, max_blocks: usize) -> Fanout {
        Fanout {
            subs: Mutex::default(),
            next: AtomicU64::new(0),
            max_bytes,
            max_blocks,
            left: Notify::new(),
        }
    }

    pub fn subscribe(self: &Arc<Self>) -> Subscription {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let queue = Arc::new(Queue::default());
        lock(&self.subs).insert(id, queue.clone());
        Subscription {
            id,
            queue,
            fanout: self.clone(),
        }
    }

    pub fn count(&self) -> usize {
        lock(&self.subs).len()
    }

    /// Queue a block for everyone. Never waits: a full queue loses its oldest blocks.
    pub fn publish(&self, block: Arc<Block>) {
        for q in lock(&self.subs).values() {
            let mut s = lock(&q.state);
            if s.end.is_some() {
                continue;
            }
            s.bytes += block.data.len();
            s.blocks.push_back(block.clone());
            while s.blocks.len() > 1
                && (s.bytes > self.max_bytes || s.blocks.len() > self.max_blocks)
            {
                if let Some(old) = s.blocks.pop_front() {
                    s.bytes -= old.data.len();
                    s.dropped += 1;
                }
            }
            drop(s);
            q.ready.notify_one();
        }
    }

    /// End the stream for everyone. `urgent` (the daemon stops): queued blocks are dropped (and
    /// counted) so the end arrives at once; otherwise it comes after them.
    pub fn end(&self, end: End, urgent: bool) {
        for q in lock(&self.subs).values() {
            let mut s = lock(&q.state);
            if urgent {
                s.dropped += s.blocks.len() as u64;
                s.blocks.clear();
                s.bytes = 0;
            }
            s.end = Some(end.clone());
            drop(s);
            q.ready.notify_one();
        }
    }
}

/// One subscriber's place in a [`Fanout`]. Dropping it leaves the stream.
#[derive(Debug)]
pub struct Subscription {
    id: u64,
    queue: Arc<Queue>,
    fanout: Arc<Fanout>,
}

impl Subscription {
    /// The next block, or the end (again and again once it ended).
    pub async fn next(&self) -> Item {
        loop {
            {
                let mut s = lock(&self.queue.state);
                if let Some(b) = s.blocks.pop_front() {
                    s.bytes -= b.data.len();
                    return Item::Block(b, s.dropped);
                }
                if let Some(e) = &s.end {
                    return Item::End(e.clone(), s.dropped);
                }
            }
            self.queue.ready.notified().await;
        }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        lock(&self.fanout.subs).remove(&self.id);
        self.fanout.left.notify_one();
    }
}

// ---------------------------------------------------------------------------------------------
// The sink

/// Totals of a stream so far.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct Totals {
    pub bytes: u64,
    pub units: u64,
    pub blocks: u64,
}

#[derive(Debug)]
struct Fill {
    description: Option<Description>,
    unit: usize,
    /// Each write is one unit and one block (`mjpeg`).
    framed: bool,
    /// The largest block: [`BLOCK_MAX`] rounded down to whole units.
    cap: usize,
    buf: Vec<u8>,
    /// When the block being built got its first byte: the flusher sends it [`FLUSH_AFTER`]
    /// later. `None` while there is nothing to send: an empty buffer, or only a partial unit
    /// that waits for its rest.
    first_at: Option<Instant>,
    seq: u64,
    /// Units in blocks that went out.
    units: u64,
    /// Every byte written (in blocks or still in `buf`); for a framed content, the bytes of the
    /// units sent (a frozen stream counts its repeats, not the units it dropped).
    bytes: u64,
    /// The last byte arrived (or the stream was described).
    last_data: Instant,
    open: bool,
    /// The last unit that went out (framed contents only): what a freeze holds.
    last_unit: Option<Arc<Block>>,
    /// Held while frozen.
    frozen: Option<Frozen>,
}

/// A frozen stream's held unit and when it goes out again.
#[derive(Debug)]
struct Frozen {
    unit: Arc<Block>,
    next: Instant,
    every: Duration,
}

#[derive(Debug)]
struct Shared {
    content: String,
    fill: Mutex<Fill>,
    described: tokio::sync::watch::Sender<bool>,
    /// A block got its first byte.
    wake: Notify,
    cancel: Cancel,
    fanout: Arc<Fanout>,
}

/// The stream sink as fillers see it (`ctx.output` during a driver's `stream()` call). Clones
/// share it. Scripts get an opaque handle they can only pass on.
#[derive(Debug, Clone)]
pub struct StreamOutput(Arc<Shared>);

impl StreamOutput {
    pub fn new(content: &str, fanout: Arc<Fanout>) -> StreamOutput {
        StreamOutput(Arc::new(Shared {
            content: content.to_string(),
            fill: Mutex::new(Fill {
                description: None,
                unit: 1,
                framed: false,
                cap: BLOCK_MAX,
                buf: Vec::new(),
                first_at: None,
                seq: 0,
                units: 0,
                bytes: 0,
                last_data: Instant::now(),
                open: true,
                last_unit: None,
                frozen: None,
            }),
            described: tokio::sync::watch::channel(false).0,
            wake: Notify::new(),
            cancel: Cancel::default(),
            fanout,
        }))
    }

    pub fn content(&self) -> &str {
        &self.0.content
    }

    /// Describe the data: once, before the first byte.
    pub fn describe(&self, raw: Map<String, Value>) -> Result<()> {
        let d = Description::parse(&self.0.content, raw)
            .map_err(|m| DeskError::ScriptFailed(format!("ctx.describe: {m}")))?;
        let mut f = lock(&self.0.fill);
        if !f.open {
            return Err(closed());
        }
        if f.description.is_some() {
            return Err(DeskError::ScriptFailed(
                "ctx.describe: the stream is already described (once, before the first byte)"
                    .into(),
            ));
        }
        f.unit = d.unit_size as usize;
        f.cap = (BLOCK_MAX / f.unit) * f.unit;
        f.framed = d.framed;
        f.last_data = Instant::now();
        f.description = Some(d);
        drop(f);
        self.0.described.send_replace(true);
        Ok(())
    }

    pub fn description(&self) -> Option<Description> {
        lock(&self.0.fill).description.clone()
    }

    /// Resolves once the stream is described.
    pub async fn described(&self) -> Description {
        let mut rx = self.0.described.subscribe();
        // The sender lives in `self`, so this only returns once described.
        let _ = rx.wait_for(|d| *d).await;
        self.description().unwrap_or(Description {
            unit_size: 1,
            samplerate: None,
            channels: None,
            width: None,
            height: None,
            fps: None,
            framed: false,
            meta: Map::new(),
        })
    }

    /// Append bytes. Full blocks go out at once; the rest within [`FLUSH_AFTER`].
    pub fn write(&self, bytes: &[u8]) -> Result<()> {
        let mut f = lock(&self.0.fill);
        if !f.open {
            return Err(closed());
        }
        if self.0.cancel.is_cancelled() {
            return Err(DeskError::Cancelled("the stream was stopped".into()));
        }
        if f.description.is_none() {
            return Err(DeskError::ScriptFailed(
                "describe the stream before filling it: ctx.describe{ into = ctx.output, … }"
                    .into(),
            ));
        }
        if bytes.is_empty() {
            return Ok(());
        }
        let now = Instant::now();
        if f.framed {
            if bytes.len() > FRAME_MAX {
                return Err(DeskError::ScriptFailed(format!(
                    "a unit of {} bytes is larger than the most a `{}` stream takes ({})",
                    bytes.len(),
                    self.0.content,
                    crate::capture::format_size(FRAME_MAX as u64)
                )));
            }
            // The source is alive even while frozen: no stall.
            f.last_data = now;
            if f.frozen.is_some() {
                return Ok(());
            }
            self.publish_unit(&mut f, bytes.to_vec());
            return Ok(());
        }
        f.last_data = now;
        f.bytes += bytes.len() as u64;
        let mut wake = false;
        let mut rest = bytes;
        while !rest.is_empty() {
            if f.buf.is_empty() {
                let want = f.cap.min(rest.len().max(64 * 1024));
                f.buf.reserve(want);
            }
            // The first byte of a block, or more bytes for a partial unit that waited.
            if f.first_at.is_none() {
                f.first_at = Some(now);
                wake = true;
            }
            let n = (f.cap - f.buf.len()).min(rest.len());
            f.buf.extend_from_slice(&rest[..n]);
            rest = &rest[n..];
            if f.buf.len() == f.cap {
                let cap = f.cap;
                self.emit(&mut f, cap);
            }
        }
        drop(f);
        if wake {
            self.0.wake.notify_one();
        }
        Ok(())
    }

    /// Send one unit of a framed content as its own block, and remember it for a freeze.
    fn publish_unit(&self, f: &mut Fill, data: Vec<u8>) {
        f.bytes += data.len() as u64;
        let block = Arc::new(Block {
            seq: f.seq,
            offset: f.units,
            data,
        });
        f.seq += 1;
        f.units += 1;
        f.last_unit = Some(block.clone());
        self.0.fanout.publish(block);
    }

    /// Freeze (hold the last unit) or unfreeze a framed stream. Freezing twice keeps the unit
    /// held first. Refused, with why, when the stream has ended, isn't framed, or has no unit
    /// yet; the caller knows whose stream it is and makes the error.
    pub fn freeze(&self, on: bool) -> std::result::Result<(), String> {
        let mut f = lock(&self.0.fill);
        if !on {
            f.frozen = None;
            return Ok(());
        }
        if !f.open || self.0.cancel.is_cancelled() {
            return Err("its stream has ended, so there is nothing to freeze".into());
        }
        if !f.framed {
            return Err(format!(
                "a `{}` stream can't be frozen, only one of whole units (such as `{MJPEG}`)",
                self.0.content
            ));
        }
        if f.frozen.is_some() {
            return Ok(());
        }
        let Some(unit) = f.last_unit.clone() else {
            return Err(
                "its stream has sent no image yet, so there is nothing to freeze; try again in a \
                 moment"
                    .into(),
            );
        };
        let own = f
            .description
            .as_ref()
            .and_then(|d| d.fps)
            .and_then(|fps| Duration::try_from_secs_f64(1.0 / fps).ok());
        let every = own.map_or(FREEZE_REPEAT, |o| o.max(FREEZE_REPEAT));
        f.frozen = Some(Frozen {
            unit,
            next: Instant::now() + every,
            every,
        });
        drop(f);
        self.0.wake.notify_one();
        Ok(())
    }

    /// Whether the stream is frozen.
    pub fn frozen(&self) -> bool {
        lock(&self.0.fill).frozen.is_some()
    }

    /// The held unit while frozen.
    pub fn frozen_unit(&self) -> Option<Vec<u8>> {
        lock(&self.0.fill)
            .frozen
            .as_ref()
            .map(|z| z.unit.data.clone())
    }

    /// Send the held unit again if it is due.
    fn repeat_frozen(&self) {
        let mut f = lock(&self.0.fill);
        let now = Instant::now();
        if !f.open {
            return;
        }
        let data = match f.frozen.as_mut() {
            Some(z) if z.next <= now => {
                z.next = now + z.every;
                z.unit.data.clone()
            }
            _ => return,
        };
        f.bytes += data.len() as u64;
        let block = Block {
            seq: f.seq,
            offset: f.units,
            data,
        };
        f.seq += 1;
        f.units += 1;
        drop(f);
        self.0.fanout.publish(Arc::new(block));
    }

    /// Send the first `n` bytes of the block being built (a multiple of the unit).
    fn emit(&self, f: &mut Fill, n: usize) {
        let data = if n == f.buf.len() {
            std::mem::take(&mut f.buf)
        } else {
            let tail = f.buf.split_off(n);
            std::mem::replace(&mut f.buf, tail)
        };
        f.first_at = if f.buf.is_empty() {
            None
        } else {
            Some(Instant::now())
        };
        let block = Block {
            seq: f.seq,
            offset: f.units,
            data,
        };
        f.seq += 1;
        f.units += (n / f.unit) as u64;
        self.0.fanout.publish(Arc::new(block));
    }

    /// Send what's there in whole units (a partial unit waits for its rest).
    pub fn flush(&self) {
        let mut f = lock(&self.0.fill);
        let n = f.buf.len() - f.buf.len() % f.unit;
        if n > 0 {
            self.emit(&mut f, n);
        } else {
            // Nothing whole to send. A partial unit has no deadline until more bytes arrive
            // (`write` sets one then); with one, the flusher would come back at once, forever.
            f.first_at = None;
        }
    }

    /// Runs next to the source: sends a block [`FLUSH_AFTER`] after its first byte, and a frozen
    /// stream's held unit every so often. Never ends.
    pub async fn flusher(&self) {
        loop {
            let due = {
                let f = lock(&self.0.fill);
                let flush = f.first_at.map(|t| t + FLUSH_AFTER);
                let repeat = f.frozen.as_ref().map(|z| z.next);
                match (flush, repeat) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                }
            };
            match due {
                None => self.0.wake.notified().await,
                Some(at) => {
                    tokio::select! {
                        _ = tokio::time::sleep_until(at.into()) => {}
                        // A freeze or a new block may be due earlier: look again.
                        _ = self.0.wake.notified() => continue,
                    }
                    let late = lock(&self.0.fill)
                        .first_at
                        .is_some_and(|t| t + FLUSH_AFTER <= Instant::now());
                    if late {
                        self.flush();
                    }
                    self.repeat_frozen();
                }
            }
        }
    }

    /// How long ago the last byte arrived (or the stream was described).
    pub fn idle(&self) -> Duration {
        lock(&self.0.fill).last_data.elapsed()
    }

    pub fn totals(&self) -> Totals {
        let f = lock(&self.0.fill);
        Totals {
            bytes: f.bytes,
            units: if f.framed {
                f.units
            } else {
                f.bytes / f.unit as u64
            },
            blocks: f.seq,
        }
    }

    /// The next block's `seq` and `offset`.
    pub fn next_position(&self) -> (u64, u64) {
        let f = lock(&self.0.fill);
        (f.seq, f.units)
    }

    /// No more writes (the driver's call ended); a freeze ends with it.
    pub fn close(&self) {
        let mut f = lock(&self.0.fill);
        f.open = false;
        f.frozen = None;
    }

    pub fn is_open(&self) -> bool {
        lock(&self.0.fill).open
    }

    /// Stop the source: host functions that fill it end, writes fail with `cancelled`.
    pub fn cancel(&self) {
        self.0.cancel.cancel();
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.cancel.is_cancelled()
    }

    pub async fn cancelled(&self) {
        self.0.cancel.cancelled().await
    }
}

/// A running stream as other commands of its device see it: what it is, a way to take its
/// blocks (a grab takes the next whole image of a camera's live stream), and its freeze. A
/// subscription keeps the stream running like any subscriber's.
#[derive(Debug, Clone)]
pub struct Tap {
    pub content: String,
    pub description: Description,
    out: StreamOutput,
}

impl Tap {
    pub fn new(description: Description, out: StreamOutput) -> Tap {
        Tap {
            content: out.content().to_string(),
            description,
            out,
        }
    }

    /// Blocks from now on.
    pub fn subscribe(&self) -> Subscription {
        self.out.0.fanout.subscribe()
    }

    /// Freeze or unfreeze the stream ([`StreamOutput::freeze`]).
    pub fn freeze(&self, on: bool) -> std::result::Result<(), String> {
        self.out.freeze(on)
    }

    /// Whether the stream is frozen (`false` once it ended).
    pub fn frozen(&self) -> bool {
        self.out.frozen()
    }

    /// The held unit while frozen.
    pub fn frozen_unit(&self) -> Option<Vec<u8>> {
        self.out.frozen_unit()
    }
}

fn closed() -> DeskError {
    DeskError::ScriptFailed("this ctx.output belongs to a stream call that has ended".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn logic(unit: u64) -> Map<String, Value> {
        let v = serde_json::json!({
            "unit_size": unit, "samplerate": 1e6, "channels": ["D0", "D1"], "driver": "x"
        });
        v.as_object().unwrap().clone()
    }

    #[test]
    fn descriptions_are_checked() {
        let d = Description::parse(LOGIC, logic(1)).unwrap();
        assert_eq!(d.unit_size, 1);
        assert_eq!(d.samplerate, Some(1e6));
        assert_eq!(d.channels.as_deref().unwrap(), ["D0", "D1"]);
        assert_eq!(d.meta["driver"], "x", "other keys are meta");
        let err = |m: Value| Description::parse(LOGIC, m.as_object().unwrap().clone()).unwrap_err();
        assert!(err(serde_json::json!({"samplerate": 1, "channels": ["a"]})).contains("unit_size"));
        assert!(
            err(serde_json::json!({"unit_size": 9, "samplerate": 1, "channels": ["a"]}))
                .contains("1 to 8")
        );
        assert!(
            err(serde_json::json!({"unit_size": 1, "samplerate": 0, "channels": ["a"]}))
                .contains("above 0")
        );
        assert!(err(serde_json::json!({"unit_size": 1, "samplerate": 1})).contains("channels"));
        let nine: Vec<String> = (0..9).map(|i| format!("D{i}")).collect();
        assert!(
            err(serde_json::json!({"unit_size": 1, "samplerate": 1, "channels": nine}))
                .contains("don't fit")
        );
        // Another content: everything is meta, unit_size optional.
        let o = Description::parse("frames", serde_json::Map::new()).unwrap();
        assert_eq!(o.unit_size, 1);
        let m = serde_json::json!({"unit_size": 4, "width": 640});
        let o = Description::parse("frames", m.as_object().unwrap().clone()).unwrap();
        assert_eq!(o.unit_size, 4);
        assert_eq!(o.meta["width"], 640);
        assert!(o.channels.is_none());
    }

    #[test]
    fn mjpeg_descriptions_need_a_size() {
        let p = |m: Value| Description::parse(MJPEG, m.as_object().unwrap().clone());
        let d = p(
            serde_json::json!({"width": 1920, "height": 1080, "fps": 60, "pixelformat": "mjpeg"}),
        )
        .unwrap();
        assert_eq!(
            (d.width, d.height, d.fps),
            (Some(1920), Some(1080), Some(60.0))
        );
        assert!(d.framed);
        assert_eq!(d.meta["pixelformat"], "mjpeg");
        assert!(
            p(serde_json::json!({"width": 1920, "height": 1080}))
                .unwrap()
                .fps
                .is_none()
        );
        assert!(
            p(serde_json::json!({"height": 1080}))
                .unwrap_err()
                .contains("width")
        );
        assert!(p(serde_json::json!({"width": 0, "height": 1080})).is_err());
        assert!(
            p(serde_json::json!({"width": 2, "height": 2, "unit_size": 1}))
                .unwrap_err()
                .contains("unit_size")
        );
    }

    #[tokio::test]
    async fn every_mjpeg_write_is_one_block() {
        let fan = Arc::new(Fanout::default());
        let sub = fan.subscribe();
        let out = StreamOutput::new(MJPEG, fan.clone());
        let d = serde_json::json!({"width": 2, "height": 2});
        out.describe(d.as_object().unwrap().clone()).unwrap();
        out.write(b"\xff\xd8one\xff\xd9").unwrap();
        out.write(&[7u8; 3 * BLOCK_MAX]).unwrap();
        let (a, _) = data(sub.next().await);
        let (b, _) = data(sub.next().await);
        assert_eq!((a.seq, a.offset, a.data.len()), (0, 0, 7));
        assert_eq!(
            (b.seq, b.offset, b.data.len()),
            (1, 1, 3 * BLOCK_MAX),
            "larger than 1 MiB, whole"
        );
        assert_eq!(out.totals().units, 2);
        assert!(out.write(&vec![0u8; FRAME_MAX + 1]).is_err());
    }

    fn data(item: Item) -> (Arc<Block>, u64) {
        match item {
            Item::Block(b, d) => (b, d),
            Item::End(..) => panic!("ended"),
        }
    }

    #[tokio::test]
    async fn blocks_are_cut_on_unit_boundaries() {
        let fan = Arc::new(Fanout::default());
        let sub = fan.subscribe();
        let out = StreamOutput::new(LOGIC, fan.clone());
        assert!(out.write(b"x").is_err(), "describe first");
        out.describe(logic(3)).unwrap();
        assert!(out.describe(logic(3)).is_err(), "once");
        // Two full blocks and a bit more, in odd pieces.
        let cap = (BLOCK_MAX / 3) * 3;
        let total = 2 * cap + 7;
        let bytes: Vec<u8> = (0..total).map(|i| (i % 251) as u8).collect();
        for piece in bytes.chunks(100_003) {
            out.write(piece).unwrap();
        }
        let (a, _) = data(sub.next().await);
        let (b, _) = data(sub.next().await);
        assert_eq!((a.seq, a.offset, a.data.len()), (0, 0, cap));
        assert_eq!((b.seq, b.offset), (1, (cap / 3) as u64));
        // The rest goes out on a flush, in whole units: 7 bytes = 2 units + 1 waiting.
        out.flush();
        let (c, _) = data(sub.next().await);
        assert_eq!(
            (c.seq, c.offset, c.data.len()),
            (2, (2 * cap / 3) as u64, 6)
        );
        assert_eq!(c.data[..], bytes[2 * cap..2 * cap + 6]);
        assert_eq!(out.totals().bytes, total as u64);
        assert_eq!(out.next_position(), (3, (2 * cap / 3 + 2) as u64));
    }

    #[tokio::test]
    async fn a_block_goes_out_a_few_ms_after_its_first_byte() {
        let fan = Arc::new(Fanout::default());
        let sub = fan.subscribe();
        let out = StreamOutput::new("bytes", fan.clone());
        out.describe(Map::new()).unwrap();
        let flusher = out.clone();
        let task = tokio::spawn(async move { flusher.flusher().await });
        out.write(b"hello").unwrap();
        let got = tokio::time::timeout(Duration::from_secs(1), sub.next())
            .await
            .unwrap();
        assert_eq!(data(got).0.data, b"hello");
        task.abort();
    }

    #[tokio::test]
    async fn a_partial_unit_waits_for_its_rest_without_spinning() {
        use std::future::Future;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let fan = Arc::new(Fanout::default());
        let sub = fan.subscribe();
        let out = StreamOutput::new("bytes", fan.clone());
        let three = serde_json::json!({ "unit_size": 3 });
        out.describe(three.as_object().unwrap().clone()).unwrap();
        // The flusher as in the daemon, with its polls counted.
        let polls = Arc::new(AtomicUsize::new(0));
        let task = {
            let (flusher, polls) = (out.clone(), polls.clone());
            tokio::spawn(async move {
                let run = flusher.flusher();
                tokio::pin!(run);
                std::future::poll_fn(|cx| {
                    polls.fetch_add(1, Ordering::Relaxed);
                    run.as_mut().poll(cx)
                })
                .await
            })
        };
        // One byte of a three-byte unit, and then nothing for a while.
        out.write(b"a").unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let n = polls.load(Ordering::Relaxed);
        assert!(
            n < 20,
            "the flusher spins while a unit is incomplete: {n} polls"
        );
        // Its rest arrives: the unit goes out within the usual few milliseconds.
        out.write(b"bc").unwrap();
        let got = tokio::time::timeout(Duration::from_secs(1), sub.next())
            .await
            .unwrap();
        assert_eq!(data(got).0.data, b"abc");
        // A whole unit and a bit: the unit goes out, the bit waits, again without spinning.
        out.write(b"defg").unwrap();
        let got = tokio::time::timeout(Duration::from_secs(1), sub.next())
            .await
            .unwrap();
        assert_eq!(data(got).0.data, b"def");
        tokio::time::sleep(Duration::from_millis(100)).await;
        let n = polls.load(Ordering::Relaxed);
        assert!(
            n < 40,
            "the flusher spins on the rest of a block: {n} polls"
        );
        task.abort();
    }

    #[tokio::test]
    async fn a_slow_subscriber_loses_the_oldest_blocks_and_counts_them() {
        let fan = Arc::new(Fanout::with_bounds(45, 100));
        let slow = fan.subscribe();
        let fast = fan.subscribe();
        let block = |seq: u64| {
            Arc::new(Block {
                seq,
                offset: seq * 10,
                data: vec![seq as u8; 10],
            })
        };
        for seq in 0..3 {
            fan.publish(block(seq));
            let (b, d) = data(fast.next().await);
            assert_eq!((b.seq, d), (seq, 0));
        }
        // The slow one holds 3 blocks; 4 more make 70 bytes: the oldest 3 go (40 are left).
        for seq in 3..7 {
            fan.publish(block(seq));
        }
        let (b, dropped) = data(slow.next().await);
        assert_eq!((b.seq, dropped), (3, 3), "oldest first, counted");
        for seq in 3..7 {
            let (b, d) = data(fast.next().await);
            assert_eq!((b.seq, d), (seq, 0), "the fast one lost nothing");
        }
        // The end comes after what's queued; urgent clears it.
        fan.end(
            End {
                seq: 7,
                offset: 70,
                envelope: Arc::new(b"{}".to_vec()),
            },
            false,
        );
        assert_eq!(data(slow.next().await).0.seq, 4);
        drop(fast);
        assert_eq!(fan.count(), 1);
        fan.end(
            End {
                seq: 7,
                offset: 70,
                envelope: Arc::new(b"{}".to_vec()),
            },
            true,
        );
        match slow.next().await {
            Item::End(e, dropped) => assert_eq!((e.seq, dropped), (7, 5)),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn a_frozen_stream_repeats_its_last_unit_and_drops_the_sources() {
        let fan = Arc::new(Fanout::default());
        let sub = fan.subscribe();
        let out = StreamOutput::new(MJPEG, fan.clone());
        let d = serde_json::json!({"width": 2, "height": 2});
        out.describe(d.as_object().unwrap().clone()).unwrap();
        assert!(out.freeze(true).unwrap_err().contains("no image yet"));
        assert!(!out.frozen());
        out.write(b"one").unwrap();
        assert_eq!(data(sub.next().await).0.data, b"one");
        let flusher = out.clone();
        let task = tokio::spawn(async move { flusher.flusher().await });

        out.freeze(true).unwrap();
        out.freeze(true).unwrap();
        assert!(out.frozen());
        assert_eq!(out.frozen_unit().as_deref(), Some(&b"one"[..]));
        // The source goes on: its units are dropped, and they keep the stall timeout away.
        let t = Instant::now();
        for _ in 0..3 {
            tokio::time::sleep(Duration::from_millis(40)).await;
            out.write(b"two").unwrap();
            assert!(out.idle() < Duration::from_millis(30));
        }
        // What subscribers get is the held unit, again, as new blocks.
        for seq in 1..4 {
            let got = tokio::time::timeout(Duration::from_secs(1), sub.next())
                .await
                .unwrap();
            let (b, _) = data(got);
            assert_eq!((b.seq, b.offset, &b.data[..]), (seq, seq, &b"one"[..]));
        }
        assert!(t.elapsed() >= FREEZE_REPEAT * 3, "{:?}", t.elapsed());
        // A late joiner gets it too.
        let late = fan.subscribe();
        let got = tokio::time::timeout(Duration::from_secs(1), late.next())
            .await
            .unwrap();
        assert_eq!(data(got).0.data, b"one");

        // Live again: the source's next unit goes out at once.
        out.freeze(false).unwrap();
        assert!(!out.frozen() && out.frozen_unit().is_none());
        out.write(b"three").unwrap();
        let mut last = Vec::new();
        while let Ok(item) = tokio::time::timeout(Duration::from_millis(250), sub.next()).await {
            last = data(item).0.data.clone();
        }
        assert_eq!(last, b"three", "nothing held is sent after it");

        // A freeze ends with the stream, and can't start after it.
        out.freeze(true).unwrap();
        out.close();
        assert!(!out.frozen());
        assert!(out.freeze(true).unwrap_err().contains("ended"));
        task.abort();

        // Only framed contents freeze.
        let bytes = StreamOutput::new("bytes", Arc::new(Fanout::default()));
        bytes.describe(Map::new()).unwrap();
        bytes.write(b"x").unwrap();
        assert!(bytes.freeze(true).unwrap_err().contains("can't be frozen"));
        assert!(bytes.freeze(false).is_ok());
    }

    #[tokio::test]
    async fn a_frozen_stream_repeats_no_faster_than_its_own_rate() {
        let fan = Arc::new(Fanout::default());
        let sub = fan.subscribe();
        let out = StreamOutput::new(MJPEG, fan.clone());
        let d = serde_json::json!({"width": 2, "height": 2, "fps": 4});
        out.describe(d.as_object().unwrap().clone()).unwrap();
        out.write(b"one").unwrap();
        data(sub.next().await);
        let flusher = out.clone();
        let task = tokio::spawn(async move { flusher.flusher().await });
        out.freeze(true).unwrap();
        let t = Instant::now();
        let got = tokio::time::timeout(Duration::from_secs(1), sub.next())
            .await
            .unwrap();
        assert_eq!(data(got).0.data, b"one");
        assert!(
            t.elapsed() >= Duration::from_millis(240),
            "{:?}",
            t.elapsed()
        );
        task.abort();
    }

    #[tokio::test]
    async fn a_cancelled_or_closed_sink_takes_nothing() {
        let out = StreamOutput::new("bytes", Arc::new(Fanout::default()));
        out.describe(Map::new()).unwrap();
        out.cancel();
        assert_eq!(out.write(b"x").unwrap_err().code(), "cancelled");
        let out = StreamOutput::new("bytes", Arc::new(Fanout::default()));
        out.close();
        assert!(out.describe(Map::new()).is_err());
    }
}
