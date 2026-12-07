//! Vendored from lite_record (github.com/jeff-hykin/lite_record, src/mcap_append.rs, same author), changed to write a
//! copy and swap it in (below) rather than edit the recording in place.
//!
//! Appending messages to a finished mcap.
//!
//! An mcap ends with a summary section (schemas, channels, chunk index,
//! statistics) and a footer that points at it. Nothing in the data section
//! refers to file offsets after itself, so a recording can grow by cutting the
//! summary off, writing new chunks where it was, and putting a summary back
//! that covers the old chunks and the new ones. Done to a clone (APFS, btrfs/xfs reflinks), a 63 GB recording gains an
//! odometry topic for the cost of writing the odometry; elsewhere a save costs one copy of the recording.
//!
//! The chunks added here land at the end of the file, so their messages are
//! not in log-time order relative to the rest. Indexed readers (Foxglove, the
//! `mcap` CLI, this crate's own `Summary`) sort by the chunk index and never
//! notice; a linear walk sees them last. Anything here that consumes time
//! series therefore sorts by stamp rather than trusting file order.
//!
//! A newer copy of a stream replaces the old one (`Appender::open_replacing`): each old chunk, with its message
//! indexes, becomes one filler record of a private opcode, which every mcap reader skips (opcodes 0x80-0xFF are left
//! to applications), and leaves the index, so a topic keeps one channel and readers see one copy of it. A retired
//! chunk that also holds channels that stay has those messages written again with the new ones. Retired chunks at
//! the end of the data section are cut off instead.
//!
//! None of that touches the recording itself: it all happens to a copy beside it (a clone where the filesystem has
//! them), which replaces the recording by an atomic rename only once it is finished and reads back. A failed or
//! cancelled write leaves the recording exactly as it was.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use mcap::records;

const NANOS_PER_SEC: u64 = 1_000_000_000;

/// Magic bytes at both ends of every mcap.
const MAGIC: [u8; 8] = [0x89, b'M', b'C', b'A', b'P', 0x30, b'\r', b'\n'];

mod op {
    pub const HEADER: u8 = 0x01;
    pub const FOOTER: u8 = 0x02;
    pub const SCHEMA: u8 = 0x03;
    pub const CHANNEL: u8 = 0x04;
    pub const MESSAGE: u8 = 0x05;
    pub const CHUNK: u8 = 0x06;
    pub const MESSAGE_INDEX: u8 = 0x07;
    pub const CHUNK_INDEX: u8 = 0x08;
    pub const ATTACHMENT_INDEX: u8 = 0x0A;
    pub const STATISTICS: u8 = 0x0B;
    pub const METADATA_INDEX: u8 = 0x0D;
    pub const SUMMARY_OFFSET: u8 = 0x0E;
    pub const DATA_END: u8 = 0x0F;
    /// Filler over a retired chunk and its message indexes (the application range, which readers skip; icp_stitch
    /// blanks its own replaced chunks with the same opcode)
    pub const FILLER: u8 = 0x80;
}

/// Uncompressed bytes per appended chunk. Small enough that a reader seeking
/// to one message decompresses little, large enough that zstd sees the
/// repetition in a stream of near-identical transforms.
const CHUNK_TARGET_BYTES: usize = 4 << 20;

/// Log time a single appended chunk may span.
///
/// Size alone is the wrong limit for what this appends. Transforms and odometry
/// are tiny, so 4 MB of them is the whole recording in one chunk — and a chunk
/// that spans the recording overlaps every other chunk in the file. A reader
/// that wants messages in log order can then no longer get there by sorting the
/// chunk index; it needs a merge. On the 58 GB grocery recording the appended
/// chunks left 2153 overlapping pairs. Capping the span keeps appended chunks
/// disjoint in time and roughly the width of the recorder's own, so sorting the
/// index is enough again.
const CHUNK_TARGET_NANOS: u64 = 5 * NANOS_PER_SEC;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Schema {
    pub name: String,
    pub encoding: String,
    pub data: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Channel {
    pub schema_id: u16,
    pub topic: String,
    pub message_encoding: String,
    pub metadata: BTreeMap<String, String>,
}

struct Pending {
    channel_id: u16,
    sequence: u32,
    log_time: u64,
    publish_time: u64,
    data: Vec<u8>,
}

/// A finished recording, open for adding messages to. The additions go into a copy beside it, which replaces the
/// recording only once it is complete and reads back (`finish`): the recording itself is never written in part.
pub struct Appender {
    /// the copy being written
    path: PathBuf,
    /// the recording it replaces on `finish`
    target: PathBuf,
    finished: bool,
    file: BufWriter<File>,
    schemas: BTreeMap<u16, Schema>,
    channels: BTreeMap<u16, Channel>,
    chunk_indexes: Vec<records::ChunkIndex>,
    attachment_indexes: Vec<records::AttachmentIndex>,
    metadata_indexes: Vec<records::MetadataIndex>,
    statistics: Option<records::Statistics>,
    sequences: HashMap<u16, u32>,
    /// The id a new channel gets: past every id the file ever used, retired ones included
    next_channel_id: u16,
    /// Messages queued with [`Appender::write`], held until they can be
    /// merged in log-time order with whatever is streamed.
    pending: Vec<Pending>,
    /// Set once streaming has begun: `pending` is sorted and `held_next` is
    /// the first of it not yet placed.
    streaming: bool,
    held_next: usize,
    /// The chunk being assembled, in log-time order, and its size so far.
    chunk: Vec<Pending>,
    chunk_bytes: usize,
    appended: u64,
    appended_chunks: usize,
}

impl Appender {
    /// Opens the recording at `path` for adding to: a copy of it, cut back to the end of its data section, that
    /// replaces it on [`Appender::finish`].
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_replacing(path, &BTreeSet::new())
    }

    /// `open`, with the channels `retire` removed first: every chunk holding one of them is retired (see the module
    /// doc) and the channels leave the summary, so for every reader, indexed or linear, they are gone. A chunk that
    /// also holds a channel not in `retire` is refused before anything is changed.
    pub fn open_replacing(target: &Path, retire: &BTreeSet<u16>) -> Result<Self> {
        // a copy beside the recording (same volume, so the rename on `finish` is atomic; a clone on APFS / reflink
        // filesystems, else a full copy), written and then swapped in whole
        let name = target.file_name().and_then(|n| n.to_str()).context("a recording path with a file name")?;
        let copy = target.with_file_name(format!(".{name}.writing"));
        std::fs::copy(target, &copy).with_context(|| format!("could not copy {} to write a new version of it", target.display()))?;
        let mut cleanup = RemoveOnDrop(Some(copy.clone()));
        let path = copy.as_path();
        let existing = File::open(path).with_context(|| format!("could not open {}", path.display()))?;
        let mapped = unsafe { memmap2::Mmap::map(&existing)? };
        let (data_end_offset, summary) = locate_summary(&mapped)
            .with_context(|| format!("{} is not a finished, indexed mcap", path.display()))?;

        let mut schemas = BTreeMap::new();
        for schema in summary.schemas.values() {
            schemas.insert(
                schema.id,
                Schema {
                    name: schema.name.clone(),
                    encoding: schema.encoding.clone(),
                    data: schema.data.to_vec(),
                },
            );
        }
        let mut channels = BTreeMap::new();
        for channel in summary.channels.values() {
            channels.insert(
                channel.id,
                Channel {
                    schema_id: channel.schema.as_ref().map_or(0, |schema| schema.id),
                    topic: channel.topic.clone(),
                    message_encoding: channel.message_encoding.clone(),
                    metadata: channel.metadata.clone(),
                },
            );
        }
        // a chunk without message indexes (one of only channel records, or a writer that skips them) is read to
        // be sure it holds nothing being replaced
        for chunk in summary.chunk_indexes.iter().filter(|chunk| !retire.is_empty() && chunk.message_index_offsets.is_empty()) {
            for message in summary.stream_chunk(&mapped, chunk)? {
                if retire.contains(&message?.channel.id) {
                    bail!("the chunk at {} holds a channel being replaced but has no message indexes", chunk.chunk_start_offset);
                }
            }
        }
        // a chunk an older version wrote with messages outside its stated span (strict readers refuse the file) is
        // rewritten too: found from its message indexes alone, so nothing is decompressed to look
        let torn = torn_chunks(&mapped, &summary);
        let (retired, chunk_indexes): (Vec<records::ChunkIndex>, Vec<records::ChunkIndex>) = summary
            .chunk_indexes
            .iter()
            .cloned()
            .partition(|chunk| torn.contains(&chunk.chunk_start_offset) || chunk.message_index_offsets.keys().any(|id| retire.contains(id)));
        // a retired chunk that also holds channels that stay: those messages are written again, with the new ones
        let mut kept: Vec<Pending> = Vec::new();
        for chunk in retired.iter().filter(|chunk| chunk.message_index_offsets.keys().any(|id| !retire.contains(id))) {
            for message in summary.stream_chunk(&mapped, chunk)? {
                let message = message?;
                if !retire.contains(&message.channel.id) {
                    kept.push(Pending { channel_id: message.channel.id, sequence: message.sequence, log_time: message.log_time, publish_time: message.publish_time, data: message.data.into_owned() });
                }
            }
        }
        let at = |offset: u64| mapped.get(offset as usize).copied();
        for chunk in &retired {
            let indexes = chunk.chunk_start_offset + chunk.chunk_length..chunk.chunk_start_offset + chunk.chunk_length + chunk.message_index_length;
            if at(chunk.chunk_start_offset) != Some(op::CHUNK) || chunk.message_index_offsets.values().any(|offset| at(*offset) != Some(op::MESSAGE_INDEX) || !indexes.contains(offset)) {
                bail!("the chunk index entry at {} doesn't point at a chunk and its message indexes", chunk.chunk_start_offset);
            }
        }
        let next_channel_id = channels.keys().next_back().map_or(1, |last| last + 1);
        channels.retain(|id, _| !retire.contains(id));
        let mut statistics = summary.stats.clone();
        if let (Some(stats), false) = (statistics.as_mut(), retired.is_empty()) {
            for id in retire {
                stats.message_count -= stats.channel_message_counts.remove(id).unwrap_or(0).min(stats.message_count);
            }
            // the kept messages are counted again as they're written
            for message in &kept {
                if let Some(count) = stats.channel_message_counts.get_mut(&message.channel_id) {
                    *count = count.saturating_sub(1);
                }
                stats.message_count = stats.message_count.saturating_sub(1);
            }
            stats.message_start_time = chunk_indexes.iter().map(|chunk| chunk.message_start_time).min().unwrap_or(0);
            stats.message_end_time = chunk_indexes.iter().map(|chunk| chunk.message_end_time).max().unwrap_or(0);
        }
        let sequences = statistics
            .as_ref()
            .map(|stats| {
                stats
                    .channel_message_counts
                    .iter()
                    .map(|(channel, count)| (*channel, *count as u32))
                    .collect()
            })
            .unwrap_or_default();
        drop(mapped);

        let file = OpenOptions::new()
            .write(true)
            .open(path)
            .with_context(|| format!("could not open {} for writing", path.display()))?;
        file.set_len(data_end_offset)?;
        // retired chunks that end the data section are cut off; the rest become filler records
        let span_end = |chunk: &records::ChunkIndex| chunk.chunk_start_offset + chunk.chunk_length + chunk.message_index_length;
        let mut data_end = data_end_offset;
        while let Some(last) = retired.iter().find(|chunk| span_end(chunk) == data_end) {
            data_end = last.chunk_start_offset;
        }
        let mut file = file;
        for chunk in retired.iter().filter(|chunk| chunk.chunk_start_offset < data_end) {
            let mut header = vec![op::FILLER];
            header.extend_from_slice(&(span_end(chunk) - chunk.chunk_start_offset - 9).to_le_bytes());
            file.seek(SeekFrom::Start(chunk.chunk_start_offset))?;
            file.write_all(&header)?;
        }
        file.set_len(data_end)?;
        let mut file = BufWriter::with_capacity(1 << 20, file);
        file.seek(SeekFrom::Start(data_end))?;

        cleanup.0 = None;
        Ok(Appender {
            path: copy,
            target: target.to_path_buf(),
            finished: false,
            file,
            schemas,
            channels,
            chunk_indexes,
            attachment_indexes: summary.attachment_indexes,
            metadata_indexes: summary.metadata_indexes,
            statistics,
            sequences,
            next_channel_id,
            pending: kept,
            streaming: false,
            held_next: 0,
            chunk: Vec::new(),
            chunk_bytes: 0,
            appended: 0,
            appended_chunks: 0,
        })
    }

    pub fn path(&self) -> &Path {
        &self.target
    }

    pub fn channels(&self) -> &BTreeMap<u16, Channel> {
        &self.channels
    }

    pub fn schemas(&self) -> &BTreeMap<u16, Schema> {
        &self.schemas
    }

    /// The id of the channel on `topic`, if the recording already has one.
    pub fn channel_id(&self, topic: &str) -> Option<u16> {
        self.channels
            .iter()
            .find(|(_, channel)| channel.topic == topic)
            .map(|(id, _)| *id)
    }

    /// Messages already on `channel_id` before this session, per the
    /// recording's own statistics.
    pub fn message_count(&self, channel_id: u16) -> u64 {
        self.statistics
            .as_ref()
            .and_then(|stats| stats.channel_message_counts.get(&channel_id).copied())
            .unwrap_or(0)
    }

    /// Reuses an identical schema already in the file, otherwise adds one.
    pub fn schema(&mut self, name: &str, encoding: &str, data: &[u8]) -> u16 {
        if let Some((id, _)) = self
            .schemas
            .iter()
            .find(|(_, schema)| schema.name == name && schema.encoding == encoding && schema.data == data)
        {
            return *id;
        }
        let id = self.schemas.keys().next_back().map_or(1, |last| last + 1);
        self.schemas.insert(
            id,
            Schema {
                name: name.into(),
                encoding: encoding.into(),
                data: data.to_vec(),
            },
        );
        id
    }

    /// The channel for `topic`, created if the file has none. An existing
    /// channel is reused as it is — its schema and metadata win — so the
    /// caller should check [`Appender::channel_id`] first when that matters.
    pub fn channel(
        &mut self,
        topic: &str,
        schema_id: u16,
        message_encoding: &str,
        metadata: &BTreeMap<String, String>,
    ) -> u16 {
        if let Some(id) = self.channel_id(topic) {
            return id;
        }
        let id = self.next_channel_id;
        self.next_channel_id += 1;
        self.channels.insert(
            id,
            Channel {
                schema_id,
                topic: topic.into(),
                message_encoding: message_encoding.into(),
                metadata: metadata.clone(),
            },
        );
        id
    }

    /// Queues one small message -- odometry, a transform -- to be held in
    /// memory and written in log-time order among everything else. Holding
    /// is what lets the appended chunks be ordered among themselves; keep it
    /// to the streams that are megabytes, and hand the big ones to
    /// [`Appender::write_stream`]. Not allowed once streaming has begun.
    pub fn write(&mut self, channel_id: u16, log_time: u64, data: Vec<u8>) -> Result<()> {
        if self.streaming {
            bail!("write after write_stream would break the chunks' time order");
        }
        let message = self.pending_message(channel_id, log_time, data)?;
        self.pending.push(message);
        Ok(())
    }

    /// Writes one message of a stream that arrives in log-time order and is
    /// too large to hold -- a whole corrected lidar topic. Nothing of it stays
    /// in memory beyond the chunk being assembled: everything held by
    /// [`Appender::write`] that is due before this message is placed first,
    /// so the chunks come out in time order, and a chunk goes to disk as soon
    /// as it reaches its size or span.
    pub fn write_stream(&mut self, channel_id: u16, log_time: u64, data: Vec<u8>) -> Result<()> {
        let message = self.pending_message(channel_id, log_time, data)?;
        if !self.streaming {
            self.pending.sort_by_key(|message| message.log_time);
            self.streaming = true;
            self.held_next = 0;
        }
        self.place_held_through(log_time)?;
        self.place(message)
    }

    fn pending_message(&mut self, channel_id: u16, log_time: u64, data: Vec<u8>) -> Result<Pending> {
        if !self.channels.contains_key(&channel_id) {
            bail!("no channel {channel_id}");
        }
        let sequence = self.sequences.entry(channel_id).or_insert(0);
        *sequence = sequence.wrapping_add(1);
        Ok(Pending {
            channel_id,
            sequence: *sequence,
            log_time,
            publish_time: log_time,
            data,
        })
    }

    /// Moves every held message stamped at or before `log_time` into the
    /// chunk, in order. `pending` is not shrunk from the front on each call --
    /// that would be quadratic -- it is walked by index and freed at the end.
    fn place_held_through(&mut self, log_time: u64) -> Result<()> {
        while self.held_next < self.pending.len() && self.pending[self.held_next].log_time <= log_time {
            let message = std::mem::replace(
                &mut self.pending[self.held_next],
                Pending { channel_id: 0, sequence: 0, log_time: 0, publish_time: 0, data: Vec::new() },
            );
            self.held_next += 1;
            self.place(message)?;
        }
        Ok(())
    }

    /// Adds one message, in log-time order, to the chunk being assembled,
    /// cutting a chunk on either limit. The span is measured from the chunk's
    /// first message, so a burst that fits in the window still gets one chunk.
    fn place(&mut self, message: Pending) -> Result<()> {
        let spans_too_long = self
            .chunk
            .first()
            .is_some_and(|first| message.log_time.saturating_sub(first.log_time) >= CHUNK_TARGET_NANOS);
        if spans_too_long {
            self.flush_current_chunk()?;
        }
        self.chunk_bytes += message.data.len() + 22 + 9;
        self.chunk.push(message);
        if self.chunk_bytes >= CHUNK_TARGET_BYTES {
            self.flush_current_chunk()?;
        }
        Ok(())
    }

    fn flush_current_chunk(&mut self) -> Result<()> {
        self.chunk_bytes = 0;
        let chunk = std::mem::take(&mut self.chunk);
        self.flush_chunk(chunk)
    }

    /// Everything still held goes out in order, after whatever was streamed.
    fn flush_all(&mut self) -> Result<()> {
        if !self.streaming {
            self.pending.sort_by_key(|message| message.log_time);
        }
        self.place_held_through(u64::MAX)?;
        self.pending = Vec::new();
        self.held_next = 0;
        self.flush_current_chunk()
    }

    pub fn appended(&self) -> u64 {
        self.appended
    }

    /// Writes `messages`, already in log-time order, as one chunk plus its
    /// message indexes.
    fn flush_chunk(&mut self, mut messages: Vec<Pending>) -> Result<()> {
        if messages.is_empty() {
            return Ok(());
        }
        // a chunk's start and end are its earliest and latest message: a stream that came out of order (two lidars'
        // scans a few microseconds apart) mustn't leave a message stamped before its chunk's start
        messages.sort_by_key(|message| message.log_time);

        // Every channel the chunk uses is declared inside it, ahead of its
        // first message, whether or not an earlier chunk declared it: a linear
        // reader needs the declaration, and a repeated identical record is
        // allowed. Schemas likewise.
        let mut body = Vec::with_capacity(CHUNK_TARGET_BYTES + 4096);
        let mut used: Vec<u16> = messages.iter().map(|message| message.channel_id).collect();
        used.sort_unstable();
        used.dedup();
        let mut declared_schemas = Vec::new();
        for channel_id in &used {
            let channel = &self.channels[channel_id];
            if channel.schema_id != 0 && !declared_schemas.contains(&channel.schema_id) {
                declared_schemas.push(channel.schema_id);
                let schema = &self.schemas[&channel.schema_id];
                write_record(&mut body, op::SCHEMA, &schema_record(channel.schema_id, schema));
            }
            write_record(&mut body, op::CHANNEL, &channel_record(*channel_id, channel));
        }

        let mut index_entries: BTreeMap<u16, Vec<(u64, u64)>> = BTreeMap::new();
        for message in &messages {
            index_entries
                .entry(message.channel_id)
                .or_default()
                .push((message.log_time, body.len() as u64));
            let mut record = Vec::with_capacity(message.data.len() + 22);
            record.extend_from_slice(&message.channel_id.to_le_bytes());
            record.extend_from_slice(&message.sequence.to_le_bytes());
            record.extend_from_slice(&message.log_time.to_le_bytes());
            record.extend_from_slice(&message.publish_time.to_le_bytes());
            record.extend_from_slice(&message.data);
            write_record(&mut body, op::MESSAGE, &record);
        }
        let message_start_time = messages.first().map_or(0, |message| message.log_time);
        let message_end_time = messages.last().map_or(0, |message| message.log_time);

        let compressed = zstd::bulk::compress(&body, 1).context("zstd failed on an appended chunk")?;
        let mut chunk = Vec::with_capacity(compressed.len() + 64);
        chunk.extend_from_slice(&message_start_time.to_le_bytes());
        chunk.extend_from_slice(&message_end_time.to_le_bytes());
        chunk.extend_from_slice(&(body.len() as u64).to_le_bytes());
        // A zero CRC means "not computed", which readers honour by skipping the
        // check; the chunk is verified by being read back at the end instead.
        chunk.extend_from_slice(&0u32.to_le_bytes());
        write_string(&mut chunk, "zstd");
        chunk.extend_from_slice(&(compressed.len() as u64).to_le_bytes());
        chunk.extend_from_slice(&compressed);

        let chunk_start_offset = self.file.stream_position()?;
        write_record(&mut self.file, op::CHUNK, &chunk);
        let chunk_length = 9 + chunk.len() as u64;

        let mut message_index_offsets = BTreeMap::new();
        let index_start = self.file.stream_position()?;
        for (channel_id, entries) in &index_entries {
            message_index_offsets.insert(*channel_id, self.file.stream_position()?);
            let mut record = Vec::with_capacity(entries.len() * 16 + 8);
            record.extend_from_slice(&channel_id.to_le_bytes());
            record.extend_from_slice(&((entries.len() * 16) as u32).to_le_bytes());
            for (log_time, offset) in entries {
                record.extend_from_slice(&log_time.to_le_bytes());
                record.extend_from_slice(&offset.to_le_bytes());
            }
            write_record(&mut self.file, op::MESSAGE_INDEX, &record);
        }
        let message_index_length = self.file.stream_position()? - index_start;

        self.chunk_indexes.push(records::ChunkIndex {
            message_start_time,
            message_end_time,
            chunk_start_offset,
            chunk_length,
            message_index_offsets,
            message_index_length,
            compression: "zstd".into(),
            compressed_size: compressed.len() as u64,
            uncompressed_size: body.len() as u64,
        });

        if let Some(stats) = self.statistics.as_mut() {
            stats.message_count += messages.len() as u64;
            stats.chunk_count += 1;
            if stats.message_count == messages.len() as u64 {
                stats.message_start_time = message_start_time;
                stats.message_end_time = message_end_time;
            } else {
                stats.message_start_time = stats.message_start_time.min(message_start_time);
                stats.message_end_time = stats.message_end_time.max(message_end_time);
            }
            for message in &messages {
                *stats.channel_message_counts.entry(message.channel_id).or_insert(0) += 1;
            }
        }
        self.appended += messages.len() as u64;
        self.appended_chunks += 1;
        Ok(())
    }

    /// Writes the last chunk and a summary covering every chunk, old and new,
    /// then reads the appended chunks back to prove they parse. Returns how
    /// many messages were appended.
    pub fn finish(mut self) -> Result<u64> {
        self.flush_all()?;
        write_record(&mut self.file, op::DATA_END, &0u32.to_le_bytes());

        let summary_start = self.file.stream_position()?;
        let mut groups: Vec<(u8, u64, u64)> = Vec::new();

        let mut group_start = summary_start;
        for (id, schema) in &self.schemas {
            write_record(&mut self.file, op::SCHEMA, &schema_record(*id, schema));
        }
        push_group(&mut groups, op::SCHEMA, group_start, self.file.stream_position()?);

        group_start = self.file.stream_position()?;
        for (id, channel) in &self.channels {
            write_record(&mut self.file, op::CHANNEL, &channel_record(*id, channel));
        }
        push_group(&mut groups, op::CHANNEL, group_start, self.file.stream_position()?);

        if let Some(stats) = self.statistics.as_mut() {
            stats.schema_count = self.schemas.len() as u16;
            stats.channel_count = self.channels.len() as u32;
            stats.chunk_count = self.chunk_indexes.len() as u32;
            group_start = self.file.stream_position()?;
            write_record(&mut self.file, op::STATISTICS, &statistics_record(stats));
            push_group(&mut groups, op::STATISTICS, group_start, self.file.stream_position()?);
        }

        group_start = self.file.stream_position()?;
        for chunk in &self.chunk_indexes {
            write_record(&mut self.file, op::CHUNK_INDEX, &chunk_index_record(chunk));
        }
        push_group(&mut groups, op::CHUNK_INDEX, group_start, self.file.stream_position()?);

        if !self.attachment_indexes.is_empty() {
            group_start = self.file.stream_position()?;
            for index in &self.attachment_indexes {
                write_record(&mut self.file, op::ATTACHMENT_INDEX, &attachment_index_record(index));
            }
            push_group(&mut groups, op::ATTACHMENT_INDEX, group_start, self.file.stream_position()?);
        }
        if !self.metadata_indexes.is_empty() {
            group_start = self.file.stream_position()?;
            for index in &self.metadata_indexes {
                write_record(&mut self.file, op::METADATA_INDEX, &metadata_index_record(index));
            }
            push_group(&mut groups, op::METADATA_INDEX, group_start, self.file.stream_position()?);
        }

        let summary_offset_start = self.file.stream_position()?;
        for (opcode, start, length) in &groups {
            let mut record = Vec::with_capacity(17);
            record.push(*opcode);
            record.extend_from_slice(&start.to_le_bytes());
            record.extend_from_slice(&length.to_le_bytes());
            write_record(&mut self.file, op::SUMMARY_OFFSET, &record);
        }

        let mut footer = Vec::with_capacity(20);
        footer.extend_from_slice(&summary_start.to_le_bytes());
        footer.extend_from_slice(&summary_offset_start.to_le_bytes());
        footer.extend_from_slice(&0u32.to_le_bytes());
        write_record(&mut self.file, op::FOOTER, &footer);
        self.file.write_all(&MAGIC)?;
        self.file.flush()?;
        self.file.get_ref().sync_all()?;

        let appended_from = self.chunk_indexes.len() - self.appended_chunks;
        verify_appended(&self.path, &self.chunk_indexes[appended_from..])?;
        std::fs::rename(&self.path, &self.target).with_context(|| format!("could not put the new version of {} in place", self.target.display()))?;
        self.finished = true;
        Ok(self.appended)
    }
}

impl Drop for Appender {
    /// An Appender dropped before `finish` (an error, a cancel) leaves the recording as it was: its copy goes.
    fn drop(&mut self) {
        if !self.finished {
            std::fs::remove_file(&self.path).ok();
        }
    }
}

/// The chunks (by start offset) whose messages fall outside their stated span, read from their message indexes.
fn torn_chunks(mapped: &[u8], summary: &mcap::Summary) -> BTreeSet<u64> {
    summary
        .chunk_indexes
        .iter()
        .filter(|chunk| {
            summary.read_message_indexes(mapped, chunk).is_ok_and(|indexes| {
                indexes.values().flatten().any(|entry| entry.log_time < chunk.message_start_time || entry.log_time > chunk.message_end_time)
            })
        })
        .map(|chunk| chunk.chunk_start_offset)
        .collect()
}

/// Rewrites the chunks of the recording at `path` that hold messages outside their stated span (what an older
/// version's appends could leave, and strict readers refuse), as any write here does on the way. Returns how many
/// there were; none leaves the file untouched.
pub fn repair(path: &Path) -> Result<usize> {
    let torn = {
        let file = File::open(path).with_context(|| format!("could not open {}", path.display()))?;
        let mapped = unsafe { memmap2::Mmap::map(&file)? };
        let (_, summary) = locate_summary(&mapped).with_context(|| format!("{} is not a finished, indexed mcap", path.display()))?;
        torn_chunks(&mapped, &summary).len()
    };
    if torn > 0 {
        Appender::open(path)?.finish()?;
    }
    Ok(torn)
}

/// Removes a path when dropped, unless taken.
struct RemoveOnDrop(Option<PathBuf>);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            std::fs::remove_file(path).ok();
        }
    }
}

/// Reads each of `chunks` back through the real reader, so an appended chunk
/// that would not parse, or holds a message outside its span, is caught before the file is handed back.
fn verify_appended(path: &Path, chunks: &[records::ChunkIndex]) -> Result<()> {
    let file = File::open(path)?;
    let mapped = unsafe { memmap2::Mmap::map(&file)? };
    let summary = mcap::Summary::read(&mapped)?.context("the summary written just now does not read back")?;
    for chunk in chunks {
        let mut count = 0u64;
        for message in summary.stream_chunk(&mapped, chunk)? {
            let message = message.with_context(|| format!("the appended chunk at {} does not read back", chunk.chunk_start_offset))?;
            // within the chunk's stated span, as strict readers (@mcap/core among them) check
            if message.log_time < chunk.message_start_time || message.log_time > chunk.message_end_time {
                bail!("the appended chunk at {} holds a message at {} outside its span {}..{}", chunk.chunk_start_offset, message.log_time, chunk.message_start_time, chunk.message_end_time);
            }
            count += 1;
        }
        if count == 0 {
            bail!("the appended chunk at {} read back empty", chunk.chunk_start_offset);
        }
    }
    Ok(())
}

fn push_group(groups: &mut Vec<(u8, u64, u64)>, opcode: u8, start: u64, end: u64) {
    if end > start {
        groups.push((opcode, start, end - start));
    }
}

/// Finds the byte offset of the DataEnd record and reads the summary behind it.
fn locate_summary(mapped: &[u8]) -> Result<(u64, mcap::Summary)> {
    if mapped.len() < 8 + 9 + 29 + 8 || mapped[..8] != MAGIC || mapped[mapped.len() - 8..] != MAGIC {
        bail!("missing mcap magic");
    }
    let footer_at = mapped.len() - 8 - 29;
    if mapped[footer_at] != op::FOOTER {
        bail!("no footer record where one should be");
    }
    let summary_start = u64::from_le_bytes(mapped[footer_at + 9..footer_at + 17].try_into().unwrap());
    if summary_start == 0 {
        bail!("the recording has no summary section (was it cut short? try mcap_recover)");
    }
    let data_end = summary_start
        .checked_sub(13)
        .filter(|offset| mapped.get(*offset as usize) == Some(&op::DATA_END))
        .context("no DataEnd record in front of the summary")?;
    let summary = mcap::Summary::read(mapped)?.context("the summary section is empty")?;
    Ok((data_end, summary))
}

fn write_record(out: &mut impl Write, opcode: u8, body: &[u8]) {
    out.write_all(&[opcode]).expect("write failed");
    out.write_all(&(body.len() as u64).to_le_bytes()).expect("write failed");
    out.write_all(body).expect("write failed");
}

fn write_string(out: &mut Vec<u8>, value: &str) {
    out.extend_from_slice(&(value.len() as u32).to_le_bytes());
    out.extend_from_slice(value.as_bytes());
}

fn schema_record(id: u16, schema: &Schema) -> Vec<u8> {
    let mut record = Vec::with_capacity(schema.data.len() + 64);
    record.extend_from_slice(&id.to_le_bytes());
    write_string(&mut record, &schema.name);
    write_string(&mut record, &schema.encoding);
    record.extend_from_slice(&(schema.data.len() as u32).to_le_bytes());
    record.extend_from_slice(&schema.data);
    record
}

fn channel_record(id: u16, channel: &Channel) -> Vec<u8> {
    let mut record = Vec::with_capacity(128);
    record.extend_from_slice(&id.to_le_bytes());
    record.extend_from_slice(&channel.schema_id.to_le_bytes());
    write_string(&mut record, &channel.topic);
    write_string(&mut record, &channel.message_encoding);
    let mut entries = Vec::new();
    for (key, value) in &channel.metadata {
        write_string(&mut entries, key);
        write_string(&mut entries, value);
    }
    record.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    record.extend_from_slice(&entries);
    record
}

fn statistics_record(stats: &records::Statistics) -> Vec<u8> {
    let mut record = Vec::with_capacity(64 + stats.channel_message_counts.len() * 10);
    record.extend_from_slice(&stats.message_count.to_le_bytes());
    record.extend_from_slice(&stats.schema_count.to_le_bytes());
    record.extend_from_slice(&stats.channel_count.to_le_bytes());
    record.extend_from_slice(&stats.attachment_count.to_le_bytes());
    record.extend_from_slice(&stats.metadata_count.to_le_bytes());
    record.extend_from_slice(&stats.chunk_count.to_le_bytes());
    record.extend_from_slice(&stats.message_start_time.to_le_bytes());
    record.extend_from_slice(&stats.message_end_time.to_le_bytes());
    record.extend_from_slice(&((stats.channel_message_counts.len() * 10) as u32).to_le_bytes());
    for (channel, count) in &stats.channel_message_counts {
        record.extend_from_slice(&channel.to_le_bytes());
        record.extend_from_slice(&count.to_le_bytes());
    }
    record
}

fn chunk_index_record(chunk: &records::ChunkIndex) -> Vec<u8> {
    let mut record = Vec::with_capacity(96 + chunk.message_index_offsets.len() * 10);
    record.extend_from_slice(&chunk.message_start_time.to_le_bytes());
    record.extend_from_slice(&chunk.message_end_time.to_le_bytes());
    record.extend_from_slice(&chunk.chunk_start_offset.to_le_bytes());
    record.extend_from_slice(&chunk.chunk_length.to_le_bytes());
    record.extend_from_slice(&((chunk.message_index_offsets.len() * 10) as u32).to_le_bytes());
    for (channel, offset) in &chunk.message_index_offsets {
        record.extend_from_slice(&channel.to_le_bytes());
        record.extend_from_slice(&offset.to_le_bytes());
    }
    record.extend_from_slice(&chunk.message_index_length.to_le_bytes());
    write_string(&mut record, &chunk.compression);
    record.extend_from_slice(&chunk.compressed_size.to_le_bytes());
    record.extend_from_slice(&chunk.uncompressed_size.to_le_bytes());
    record
}

fn attachment_index_record(index: &records::AttachmentIndex) -> Vec<u8> {
    let mut record = Vec::with_capacity(96);
    record.extend_from_slice(&index.offset.to_le_bytes());
    record.extend_from_slice(&index.length.to_le_bytes());
    record.extend_from_slice(&index.log_time.to_le_bytes());
    record.extend_from_slice(&index.create_time.to_le_bytes());
    record.extend_from_slice(&index.data_size.to_le_bytes());
    write_string(&mut record, &index.name);
    write_string(&mut record, &index.media_type);
    record
}

fn metadata_index_record(index: &records::MetadataIndex) -> Vec<u8> {
    let mut record = Vec::with_capacity(48);
    record.extend_from_slice(&index.offset.to_le_bytes());
    record.extend_from_slice(&index.length.to_le_bytes());
    write_string(&mut record, &index.name);
    record
}

/// The profile and library named in the file's header record.
pub fn header(mapped: &[u8]) -> Result<(String, String)> {
    if mapped.len() < 17 || mapped[..8] != MAGIC || mapped[8] != op::HEADER {
        bail!("missing mcap header");
    }
    let mut cursor = 17;
    let string = |cursor: &mut usize| -> Result<String> {
        let length = u32::from_le_bytes(mapped[*cursor..*cursor + 4].try_into()?) as usize;
        let text = std::str::from_utf8(&mapped[*cursor + 4..*cursor + 4 + length])?.to_string();
        *cursor += 4 + length;
        Ok(text)
    };
    let profile = string(&mut cursor)?;
    let library = string(&mut cursor)?;
    Ok((profile, library))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a small finished recording with one channel, so an appender can
    /// be opened on it.
    fn finished_recording(name: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("lite_append_{name}_{}.mcap", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let file = std::fs::File::create(&path).unwrap();
        let mut writer = mcap::Writer::new(std::io::BufWriter::new(file)).unwrap();
        let schema = writer.add_schema("std_msgs/msg/String", "ros2msg", b"string data").unwrap();
        let channel = writer.add_channel(schema, "/seed", "cdr", &std::collections::BTreeMap::new()).unwrap();
        writer
            .write_to_known_channel(
                &mcap::records::MessageHeader { channel_id: channel, sequence: 1, log_time: 1_000, publish_time: 1_000 },
                b"seed",
            )
            .unwrap();
        writer.finish().unwrap();
        path
    }

    fn appended_in_order(path: &std::path::Path) -> Vec<(String, u64)> {
        let file = std::fs::File::open(path).unwrap();
        let mapped = unsafe { memmap2::Mmap::map(&file).unwrap() };
        let summary = mcap::Summary::read(&mapped).unwrap().unwrap();
        let mut chunks = summary.chunk_indexes.clone();
        chunks.sort_by_key(|chunk| chunk.chunk_start_offset);
        let mut out = Vec::new();
        for chunk in &chunks {
            for message in summary.stream_chunk(&mapped, chunk).unwrap() {
                let message = message.unwrap();
                out.push((message.channel.topic.clone(), message.log_time));
            }
        }
        out
    }

    #[test]
    fn a_streamed_topic_is_merged_in_time_with_the_held_ones_and_chunks_stay_ordered() {
        let path = finished_recording("stream");
        let mut appender = Appender::open(&path).unwrap();
        let schema = appender.schema("std_msgs/msg/String", "ros2msg", b"string data");
        let small = appender.channel("/small", schema, "cdr", &std::collections::BTreeMap::new());
        let big = appender.channel("/big", schema, "cdr", &std::collections::BTreeMap::new());
        // Held: every 2 s across the run, written out of arrival order on purpose.
        for stamp in [8_000_000_000u64, 2_000_000_000, 6_000_000_000, 4_000_000_000] {
            appender.write(small, stamp, b"s".to_vec()).unwrap();
        }
        // Streamed: one message a second, each a megabyte, so several chunks
        // are cut before the stream ends.
        for second in 1..=9u64 {
            appender.write_stream(big, second * 1_000_000_000, vec![b'b'; 1 << 20]).unwrap();
        }
        // Held messages may not be added once the stream has begun.
        assert!(appender.write(small, 5, b"late".to_vec()).is_err());
        let appended = appender.finish().unwrap();
        assert_eq!(appended, 13);

        let messages = appended_in_order(&path);
        let stamps: Vec<u64> = messages.iter().skip(1).map(|(_, stamp)| *stamp).collect();
        let mut sorted = stamps.clone();
        sorted.sort_unstable();
        assert_eq!(stamps, sorted, "appended messages must come out in log-time order");
        assert_eq!(messages.iter().filter(|(topic, _)| topic == "/small").count(), 4);
        assert_eq!(messages.iter().filter(|(topic, _)| topic == "/big").count(), 9);

        // Appended chunks are disjoint in time: no chunk starts before the
        // previous one ends.
        let file = std::fs::File::open(&path).unwrap();
        let mapped = unsafe { memmap2::Mmap::map(&file).unwrap() };
        let summary = mcap::Summary::read(&mapped).unwrap().unwrap();
        let mut chunks = summary.chunk_indexes.clone();
        chunks.sort_by_key(|chunk| chunk.chunk_start_offset);
        assert!(chunks.len() >= 3, "expected several appended chunks, got {}", chunks.len());
        for pair in chunks[1..].windows(2) {
            assert!(pair[1].message_start_time >= pair[0].message_end_time, "{pair:?}");
        }
        std::fs::remove_file(&path).ok();
    }
    use std::collections::BTreeMap;

    fn scratch(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("lite_record_append_{name}_{}.mcap", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()))
    }

    /// A small recording written by the ordinary writer: two channels, three
    /// chunks, a summary.
    fn write_recording(path: &Path, messages: u32) {
        let file = File::create(path).unwrap();
        let mut writer = mcap::WriteOptions::new()
            .compression(Some(mcap::Compression::Zstd))
            .chunk_size(Some(2048))
            .profile("ros2")
            .create(BufWriter::new(file))
            .unwrap();
        let schema = writer.add_schema("std_msgs/msg/String", "ros2msg", b"string data").unwrap();
        let first = writer.add_channel(schema, "/first", "cdr", &BTreeMap::new()).unwrap();
        let second = writer.add_channel(schema, "/second", "cdr", &BTreeMap::new()).unwrap();
        for index in 0..messages {
            let channel_id = if index % 2 == 0 { first } else { second };
            writer
                .write_to_known_channel(
                    &records::MessageHeader {
                        channel_id,
                        sequence: index,
                        log_time: 1_000 + index as u64 * 100,
                        publish_time: 1_000 + index as u64 * 100,
                    },
                    &[index as u8; 200],
                )
                .unwrap();
        }
        writer.finish().unwrap();
    }

    fn read_all(path: &Path) -> Vec<(String, u64, Vec<u8>)> {
        let bytes = std::fs::read(path).unwrap();
        mcap::MessageStream::new(&bytes)
            .unwrap()
            .map(|message| {
                let message = message.unwrap();
                (message.channel.topic.clone(), message.log_time, message.data.to_vec())
            })
            .collect()
    }

    #[test]
    fn appended_messages_join_the_index_and_the_originals_are_untouched() {
        let path = scratch("basic");
        write_recording(&path, 40);
        let before = read_all(&path);
        let size_before = std::fs::metadata(&path).unwrap().len();

        let mut appender = Appender::open(&path).unwrap();
        assert_eq!(appender.channel_id("/first"), Some(1));
        let schema = appender.schema("nav_msgs/msg/Odometry", "ros2msg", b"fake");
        let mut metadata = BTreeMap::new();
        metadata.insert("k".to_string(), "v".to_string());
        let odometry = appender.channel("/odom", schema, "cdr", &metadata);
        // Out of order on purpose: the chunk must sort them.
        for log_time in [2_500u64, 1_050, 3_000] {
            appender.write(odometry, log_time, log_time.to_le_bytes().to_vec()).unwrap();
        }
        assert_eq!(appender.finish().unwrap(), 3);

        let after = read_all(&path);
        assert_eq!(&after[..before.len()], &before[..]);
        let appended: Vec<u64> = after[before.len()..].iter().map(|(_, log_time, _)| *log_time).collect();
        assert_eq!(appended, vec![1_050, 2_500, 3_000]);
        assert!(after[before.len()..].iter().all(|(topic, _, _)| topic == "/odom"));
        assert!(std::fs::metadata(&path).unwrap().len() > size_before);

        let bytes = std::fs::read(&path).unwrap();
        let summary = mcap::Summary::read(&bytes).unwrap().unwrap();
        let stats = summary.stats.clone().unwrap();
        assert_eq!(stats.message_count, 43);
        assert_eq!(stats.channel_count, 3);
        assert_eq!(stats.schema_count, 2);
        assert_eq!(stats.message_end_time, 1_000 + 39 * 100);
        assert_eq!(stats.channel_message_counts[&odometry], 3);
        let channel = &summary.channels[&odometry];
        assert_eq!(channel.topic, "/odom");
        assert_eq!(channel.metadata.get("k").map(String::as_str), Some("v"));
        assert_eq!(summary.chunk_indexes.len(), stats.chunk_count as usize);
        // The appended chunk is reachable through the index on its own.
        let last = summary.chunk_indexes.iter().max_by_key(|chunk| chunk.chunk_start_offset).unwrap();
        let indexed: Vec<u64> = summary
            .stream_chunk(&bytes, last)
            .unwrap()
            .map(|message| message.unwrap().log_time)
            .collect();
        assert_eq!(indexed, vec![1_050, 2_500, 3_000]);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn appending_to_an_existing_channel_continues_it() {
        let path = scratch("existing");
        write_recording(&path, 10);
        let mut appender = Appender::open(&path).unwrap();
        let first = appender.channel_id("/first").unwrap();
        assert_eq!(appender.message_count(first), 5);
        let schema = appender.schema("std_msgs/msg/String", "ros2msg", b"string data");
        assert_eq!(schema, appender.channels()[&first].schema_id, "an identical schema is reused");
        assert_eq!(appender.channel("/first", schema, "cdr", &BTreeMap::new()), first);
        appender.write(first, 9_000, vec![1]).unwrap();
        appender.finish().unwrap();

        let bytes = std::fs::read(&path).unwrap();
        let summary = mcap::Summary::read(&bytes).unwrap().unwrap();
        assert_eq!(summary.channels.len(), 2);
        assert_eq!(summary.stats.unwrap().channel_message_counts[&first], 6);
        let last = read_all(&path).pop().unwrap();
        assert_eq!(last.0, "/first");
        assert_eq!(last.1, 9_000);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn a_large_append_spans_several_chunks_that_all_read_back() {
        let path = scratch("large");
        write_recording(&path, 4);
        let mut appender = Appender::open(&path).unwrap();
        let schema = appender.schema("x", "ros2msg", b"y");
        let channel = appender.channel("/bulk", schema, "cdr", &BTreeMap::new());
        let payload = vec![7u8; 100_000];
        for index in 0..100u64 {
            appender.write(channel, index, payload.clone()).unwrap();
        }
        appender.finish().unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let summary = mcap::Summary::read(&bytes).unwrap().unwrap();
        assert!(summary.chunk_indexes.len() > 3, "{}", summary.chunk_indexes.len());
        assert_eq!(read_all(&path).len(), 104);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn a_recording_without_a_summary_is_refused_rather_than_damaged() {
        let path = scratch("truncated");
        write_recording(&path, 10);
        let bytes = std::fs::read(&path).unwrap();
        std::fs::write(&path, &bytes[..bytes.len() - 100]).unwrap();
        let error = match Appender::open(&path) {
            Ok(_) => panic!("a truncated file was accepted"),
            Err(error) => error,
        };
        assert!(format!("{error:#}").contains("not a finished, indexed mcap"), "{error:#}");
        assert_eq!(std::fs::read(&path).unwrap().len(), bytes.len() - 100, "the file was not touched");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn the_header_names_the_profile_and_library() {
        let path = scratch("header");
        write_recording(&path, 2);
        let bytes = std::fs::read(&path).unwrap();
        let (profile, library) = header(&bytes).unwrap();
        assert_eq!(profile, "ros2");
        assert!(library.starts_with("mcap-rust"), "{library}");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn replacing_a_channel_that_shares_a_chunk_with_another_keeps_the_other() {
        let path = finished_recording("mixed");
        let mut appender = Appender::open(&path).unwrap();
        let a = appender.channel("/a", 0, "lcm", &BTreeMap::new());
        let b = appender.channel("/b", 0, "lcm", &BTreeMap::new());
        appender.write(a, 1, b"a".to_vec()).unwrap();
        appender.write(b, 2, b"b".to_vec()).unwrap();
        appender.finish().unwrap();
        // /a and /b share a chunk: replacing /a writes /b's message again
        let mut appender = Appender::open_replacing(&path, &BTreeSet::from([a])).unwrap();
        let a2 = appender.channel("/a", 0, "lcm", &BTreeMap::new());
        appender.write(a2, 3, b"a2".to_vec()).unwrap();
        appender.finish().unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let summary = mcap::Summary::read(&bytes).unwrap().unwrap();
        let mut read: Vec<(String, u64, Vec<u8>)> = Vec::new();
        for chunk in &summary.chunk_indexes {
            for message in summary.stream_chunk(&bytes, chunk).unwrap() {
                let message = message.unwrap();
                read.push((message.channel.topic.clone(), message.log_time, message.data.to_vec()));
            }
        }
        read.sort_by_key(|m| m.1);
        let ours: Vec<(&str, u64, &[u8])> = read.iter().filter(|m| m.0 != "/seed").map(|m| (m.0.as_str(), m.1, m.2.as_slice())).collect();
        assert_eq!(ours, vec![("/b", 2, &b"b"[..]), ("/a", 3, &b"a2"[..])]);
        assert_eq!(summary.stats.unwrap().channel_message_counts[&b], 1, "/b counted once");
        // both together: every trace of the channels goes
        let ids: BTreeSet<u16> = summary.channels.values().filter(|c| c.topic != "/seed").map(|c| c.id).collect();
        Appender::open_replacing(&path, &ids).unwrap().finish().unwrap();
        let topics: Vec<String> = appended_in_order(&path).into_iter().map(|(topic, _)| topic).collect();
        assert_eq!(topics, ["/seed"]);
        let _ = std::fs::remove_file(&path);
    }

    /// The recording is never written in part: until `finish`, changes go to a copy beside it, and a write dropped
    /// half way (an error, a cancel) leaves the recording byte for byte as it was and no copy behind.
    #[test]
    fn an_unfinished_write_leaves_the_recording_as_it_was() {
        let path = scratch("atomic");
        write_recording(&path, 40);
        let before = std::fs::read(&path).unwrap();
        let mut appender = Appender::open_replacing(&path, &BTreeSet::from([1])).unwrap();
        let odometry = appender.channel("/odom", 0, "lcm", &BTreeMap::new());
        for t in 0..2000u64 {
            appender.write_stream(odometry, 1_000 + t, vec![7; 4096]).unwrap();
        }
        assert_eq!(std::fs::read(&path).unwrap(), before, "untouched while writing");
        let copy = path.with_file_name(format!(".{}.writing", path.file_name().unwrap().to_str().unwrap()));
        assert!(copy.exists());
        drop(appender);
        assert_eq!(std::fs::read(&path).unwrap(), before, "untouched after a dropped write");
        assert!(!copy.exists(), "the copy is cleaned up");
        std::fs::remove_file(&path).ok();
    }

    /// A stream whose stamps come slightly out of order (two lidars' scans microseconds apart) still makes chunks
    /// whose stated start and end hold every message in them.
    #[test]
    fn an_out_of_order_stream_still_makes_chunks_that_hold_their_messages() {
        let path = scratch("unordered");
        write_recording(&path, 4);
        let mut appender = Appender::open(&path).unwrap();
        let scans = appender.channel("/scans", 0, "lcm", &BTreeMap::new());
        for t in [5_000u64, 4_990, 5_100, 5_095, 5_200] {
            appender.write_stream(scans, t, vec![1; 16]).unwrap();
        }
        appender.finish().unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let summary = mcap::Summary::read(&bytes).unwrap().unwrap();
        for chunk in &summary.chunk_indexes {
            for message in summary.stream_chunk(&bytes, chunk).unwrap() {
                let message = message.unwrap();
                assert!((chunk.message_start_time..=chunk.message_end_time).contains(&message.log_time), "{} outside {}..{}", message.log_time, chunk.message_start_time, chunk.message_end_time);
            }
        }
        std::fs::remove_file(&path).ok();
    }
}
