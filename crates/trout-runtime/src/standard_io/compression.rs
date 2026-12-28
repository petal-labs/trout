//! Pool-scoped RFC 8878 and RFC 7932 providers. Decoder output is counted before
//! it enters the result buffer. Zstd input staging holds at most one wire block.
use super::slots::admit;
use super::{CoreCtx, FileTable, Op, Subsystem, SubsystemState, UNKNOWN_OP, last_owned};
use brotli::{
    BrotliDecompressStream, BrotliResult, BrotliState, CompressorWriter, enc::StandardAlloc,
};
use ruzstd::{
    decoding::{BlockDecodingStrategy, FrameDecoder, errors::FrameDecoderError},
    encoding::{CompressionLevel, compress_to_vec},
};
use std::{collections::BTreeMap, fmt, io::Write};

const INVALID: i64 = -1;
const CHECKSUM: i64 = -2;
const LIMIT: i64 = -3;
const FULL: i64 = -4;
const UNSUPPORTED: i64 = -5;
const STATE: i64 = -6;
const BLOCK: usize = 128 * 1024;
type CodecResult<T> = Result<T, i64>;

struct Output {
    data: Vec<u8>,
    read: usize,
    total: u64,
    limit: u64,
    budget: u64,
}

impl Output {
    fn append(&mut self, data: &[u8]) -> CodecResult<()> {
        self.total = self.total.checked_add(data.len() as u64).ok_or(LIMIT)?;
        if self.total > self.limit {
            return Err(LIMIT);
        }
        // A one-shot call counts the remainder after the destination pool fills.
        // This preserves error precedence without materializing discarded output.
        if self.total <= self.budget {
            let needed = self.data.len().checked_add(data.len()).ok_or(FULL)?;
            if needed > self.data.capacity() {
                let max = usize::try_from(self.budget.min(self.limit)).unwrap_or(usize::MAX);
                let size = needed.max(self.data.capacity().saturating_mul(2).min(max));
                self.data
                    .try_reserve_exact(size - self.data.len())
                    .map_err(|_| FULL)?;
            }
            self.data.extend_from_slice(data);
        }
        Ok(())
    }

    fn available(&self) -> i64 {
        if self.total > self.budget {
            FULL
        } else {
            (self.data.len() - self.read) as i64
        }
    }

    fn read(&mut self, dest: &mut [u8]) -> i64 {
        if self.total > self.budget {
            return FULL;
        }
        let n = dest.len().min(self.data.len() - self.read);
        dest[..n].copy_from_slice(&self.data[self.read..self.read + n]);
        self.read += n;
        if self.read == self.data.len() {
            self.data.clear();
            self.read = 0;
        } else if self.read >= BLOCK && self.read >= self.data.len() / 2 {
            self.data.drain(..self.read);
            self.read = 0;
        }
        n as i64
    }
}

fn zstd_error(err: FrameDecoderError) -> i64 {
    match err {
        FrameDecoderError::WindowSizeTooBig { .. } | FrameDecoderError::DictNotProvided { .. } => {
            UNSUPPORTED
        }
        _ => INVALID,
    }
}

#[derive(Default)]
struct ZstdReader {
    decoder: FrameDecoder,
    pending: Vec<u8>,
    in_frame: bool,
    checksum: bool,
    declared: Option<u64>,
    start: u64,
    skip: usize,
    seen: bool,
}

impl ZstdReader {
    // Return the consumed prefix, or zero when the next header or block is incomplete.
    fn step(&mut self, data: &[u8], out: &mut Output) -> CodecResult<usize> {
        if self.skip != 0 {
            let n = self.skip.min(data.len());
            self.skip -= n;
            return Ok(n);
        }
        if !self.in_frame {
            let Some(prefix) = data.get(..5) else {
                return Ok(0);
            };
            let magic = u32::from_le_bytes(prefix[..4].try_into().unwrap());
            if (0x184d_2a50..=0x184d_2a5f).contains(&magic) {
                let Some(size) = data.get(4..8) else {
                    return Ok(0);
                };
                self.skip = u32::from_le_bytes(size.try_into().unwrap()) as usize;
                self.seen = true;
                return Ok(8);
            }
            if magic != 0xfd2f_b528 {
                return Err(INVALID);
            }
            let flags = prefix[4];
            if flags & 8 != 0 {
                return Err(INVALID);
            }
            let single = flags & 32 != 0;
            let fcs = [usize::from(single), 2, 4, 8][usize::from(flags >> 6)];
            let dict = [0, 1, 2, 4][usize::from(flags & 3)];
            let size = 5 + usize::from(!single) + dict + fcs;
            if data.len() < size {
                return Ok(0);
            }
            // RFC 8878 requires support for windows up to 8 MiB.
            self.decoder.set_max_window_size(8 << 20);
            if fcs != 0 {
                let mut bytes = [0; 8];
                bytes[..fcs].copy_from_slice(&data[size - fcs..size]);
                let n = u64::from_le_bytes(bytes) + if fcs == 2 { 256 } else { 0 };
                if n > out.limit - out.total {
                    return Err(LIMIT);
                }
                self.declared = Some(n);
            } else {
                self.declared = None;
            }
            self.decoder.init(&data[..size]).map_err(zstd_error)?;
            self.start = out.total;
            self.in_frame = true;
            self.checksum = flags & 4 != 0;
            return Ok(size);
        }
        let Some(h) = data.get(..3) else { return Ok(0) };
        let header = u32::from_le_bytes([h[0], h[1], h[2], 0]);
        let count = (header >> 3) as usize;
        let kind = (header >> 1) & 3;
        let last = header & 1 != 0;
        if count > BLOCK || kind == 3 {
            return Err(INVALID);
        }
        let wire =
            3 + if kind == 1 { 1 } else { count } + if last && self.checksum { 4 } else { 0 };
        if data.len() < wire {
            return Ok(0);
        }
        self.decoder
            .decode_blocks(&data[..wire], BlockDecodingStrategy::UptoBlocks(1))
            .map_err(zstd_error)?;
        if self.decoder.can_collect() as u64 > out.limit - out.total {
            return Err(LIMIT);
        }
        if let Some(bytes) = self.decoder.collect() {
            out.append(&bytes)?;
        }
        if last {
            if self.checksum
                && self.decoder.get_checksum_from_data() != self.decoder.get_calculated_checksum()
            {
                return Err(CHECKSUM);
            }
            if self.declared.is_some_and(|n| n != out.total - self.start) {
                return Err(INVALID);
            }
            self.in_frame = false;
            self.seen = true;
        }
        Ok(wire)
    }

    fn update(&mut self, data: &[u8], out: &mut Output) -> CodecResult<()> {
        let mut pending = std::mem::take(&mut self.pending);
        for chunk in data.chunks(8192) {
            pending.extend_from_slice(chunk);
            let mut at = 0;
            while at < pending.len() {
                let n = self.step(&pending[at..], out)?;
                if n == 0 {
                    break;
                }
                at += n;
            }
            pending.drain(..at);
        }
        self.pending = pending;
        Ok(())
    }
}

type BrotliDecoder = BrotliState<StandardAlloc, StandardAlloc, StandardAlloc>;

enum Provider {
    ZstdEncoder(Vec<u8>),
    ZstdDecoder(Box<ZstdReader>),
    BrotliEncoder(Box<CompressorWriter<Vec<u8>>>),
    BrotliDecoder(Box<BrotliDecoder>, bool),
}

impl Provider {
    fn update(&mut self, data: &[u8], out: &mut Output) -> CodecResult<()> {
        match self {
            Self::ZstdEncoder(pending) => {
                let mut input = data;
                while !input.is_empty() {
                    let n = input.len().min(BLOCK - pending.len());
                    pending.extend_from_slice(&input[..n]);
                    input = &input[n..];
                    if pending.len() == BLOCK {
                        out.append(&compress_to_vec(
                            pending.as_slice(),
                            CompressionLevel::Fastest,
                        ))?;
                        pending.clear();
                    }
                }
            }
            Self::ZstdDecoder(reader) => reader.update(data, out)?,
            Self::BrotliEncoder(writer) => {
                for chunk in data.chunks(8192) {
                    writer.write_all(chunk).map_err(|_| FULL)?;
                    out.append(writer.get_ref())?;
                    writer.get_mut().clear();
                }
            }
            Self::BrotliDecoder(state, ended) => {
                if *ended {
                    return if data.is_empty() {
                        Ok(())
                    } else {
                        Err(INVALID)
                    };
                }
                let mut left = data.len();
                let mut offset = 0;
                let mut total = 0;
                let mut buffer = [0; 8192];
                loop {
                    let mut size = buffer.len();
                    let mut written = 0;
                    let result = BrotliDecompressStream(
                        &mut left,
                        &mut offset,
                        data,
                        &mut size,
                        &mut written,
                        &mut buffer,
                        &mut total,
                        state,
                    );
                    out.append(&buffer[..written])?;
                    match result {
                        BrotliResult::NeedsMoreInput => break,
                        BrotliResult::NeedsMoreOutput => continue,
                        BrotliResult::ResultSuccess if left == 0 => {
                            *ended = true;
                            break;
                        }
                        _ => return Err(INVALID),
                    }
                }
            }
        }
        Ok(())
    }

    fn flush(&mut self, out: &mut Output) -> CodecResult<()> {
        match self {
            Self::ZstdEncoder(pending) if !pending.is_empty() => {
                out.append(&compress_to_vec(
                    pending.as_slice(),
                    CompressionLevel::Fastest,
                ))?;
                pending.clear();
            }
            Self::BrotliEncoder(writer) => {
                writer.flush().map_err(|_| FULL)?;
                out.append(writer.get_ref())?;
                writer.get_mut().clear();
            }
            _ => {}
        }
        Ok(())
    }

    fn finish(self, out: &mut Output) -> CodecResult<()> {
        match self {
            Self::ZstdEncoder(rest) => {
                if !rest.is_empty() || out.total == 0 {
                    out.append(&compress_to_vec(rest.as_slice(), CompressionLevel::Fastest))?;
                }
            }
            Self::ZstdDecoder(reader)
                if reader.in_frame
                    || reader.skip != 0
                    || !reader.pending.is_empty()
                    || !reader.seen =>
            {
                return Err(INVALID);
            }
            Self::BrotliEncoder(writer) => out.append(&writer.finish().map_err(|_| FULL)?)?,
            Self::BrotliDecoder(_, false) => return Err(INVALID),
            _ => {}
        }
        Ok(())
    }
}

pub(super) struct Stream {
    provider: Option<Provider>,
    output: Output,
    failed: Option<i64>,
}

impl fmt::Debug for Stream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompressionStream")
            .field("output_bytes", &self.output.total)
            .finish_non_exhaustive()
    }
}

/// Live compression streams, the Compress subsystem's slot.
#[derive(Debug, Default)]
pub(super) struct Streams(BTreeMap<i64, (usize, Stream)>);

impl SubsystemState for Streams {
    fn subsystem(&self) -> Subsystem {
        Subsystem::Compress
    }
    fn last_owned(&self, start: usize, extent: usize) -> Option<i64> {
        last_owned(&self.0, start, extent)
    }
    fn close(&mut self, core: &mut CoreCtx<'_>, id: i64) -> bool {
        if self.0.remove(&id).is_none() {
            return false;
        }
        core.released(id);
        true
    }
    fn active(&self) -> usize {
        self.0.len()
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

impl FileTable {
    pub(super) fn compress_input(&mut self, op: i64, data: &[u8], arg: i64, owner: usize) -> i64 {
        if !admit(Subsystem::Compress, op) {
            return UNKNOWN_OP;
        }
        if (Op::ZstdEncode as i64..=Op::CompressionClose as i64).contains(&op)
            || op == Op::CompressionFlush as i64
        {
            return self.compression_input(op, data, arg, owner);
        }
        UNKNOWN_OP
    }

    pub(super) fn compress_output(&mut self, op: i64, buf: &mut [u8], arg: i64) -> i64 {
        if !admit(Subsystem::Compress, op) {
            return UNKNOWN_OP;
        }
        if op == Op::CompressionRead as i64 {
            return self.compression_read(arg, buf);
        }
        UNKNOWN_OP
    }

    fn compression_input(&mut self, op: i64, data: &[u8], arg: i64, owner: usize) -> i64 {
        if (Op::ZstdEncode as i64..=Op::BrotliDecode as i64).contains(&op) {
            let Ok(limit) = u64::try_from(arg) else {
                return LIMIT;
            };
            let Some(id) = self.services.new_id() else {
                return FULL;
            };
            let provider = match op {
                x if x == Op::ZstdEncode as i64 => Provider::ZstdEncoder(Vec::new()),
                x if x == Op::ZstdDecode as i64 => Provider::ZstdDecoder(Box::default()),
                x if x == Op::BrotliEncode as i64 => Provider::BrotliEncoder(Box::new(
                    CompressorWriter::new(Vec::new(), 8192, 4, 20),
                )),
                _ => Provider::BrotliDecoder(
                    Box::new(BrotliState::new_strict(
                        StandardAlloc {},
                        StandardAlloc {},
                        StandardAlloc {},
                    )),
                    false,
                ),
            };
            self.slots.get_or_insert::<Streams>().0.insert(
                id,
                (
                    owner,
                    Stream {
                        provider: Some(provider),
                        failed: None,
                        output: Output {
                            data: Vec::new(),
                            read: 0,
                            total: 0,
                            limit,
                            budget: limit,
                        },
                    },
                ),
            );
            if let Some(scope) = &mut self.services.scope {
                scope.acquired(id);
            }
            return id;
        }
        if op == Op::CompressionClose as i64 {
            let core = &mut CoreCtx {
                services: &mut self.services,
            };
            return if self.slots.get_or_insert::<Streams>().close(core, arg) {
                0
            } else {
                STATE
            };
        }
        let Some((_, stream)) = self.slots.get_or_insert::<Streams>().0.get_mut(&arg) else {
            return STATE;
        };
        if let Some(e) = stream.failed {
            return e;
        }
        if op == Op::CompressionAvailable as i64 {
            return stream.output.available();
        }
        let Some(provider) = &mut stream.provider else {
            return STATE;
        };
        let res = if op == Op::CompressionBudget as i64 {
            let Ok(word) = data.try_into() else {
                return STATE;
            };
            let Ok(budget) = u64::try_from(i64::from_le_bytes(word)) else {
                return FULL;
            };
            stream.output.budget = budget;
            Ok(())
        } else if op == Op::CompressionUpdate as i64 {
            provider.update(data, &mut stream.output)
        } else if op == Op::CompressionFlush as i64 {
            provider.flush(&mut stream.output)
        } else if op == Op::CompressionFinish as i64 {
            stream.provider.take().unwrap().finish(&mut stream.output)
        } else {
            return STATE;
        };
        match res {
            Ok(()) => 0,
            Err(e) => {
                stream.failed = Some(e);
                e
            }
        }
    }

    fn compression_read(&mut self, id: i64, buf: &mut [u8]) -> i64 {
        self.slot_mut::<Streams>()
            .0
            .get_mut(&id)
            .map_or(STATE, |(_, s)| {
                s.failed.unwrap_or_else(|| s.output.read(buf))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn providers_release_on_finish_close_and_pool_exit() {
        for mut table in [FileTable::default(), FileTable::simulated()] {
            let open = |t: &mut FileTable, owner| {
                t.compression_input(Op::ZstdEncode as i64, b"", 1024, owner)
            };
            let outer = open(&mut table, 100);
            let inner = open(&mut table, 120);
            assert_eq!(table.active(), 2);
            assert_eq!(
                table.compression_input(Op::CompressionUpdate as i64, b"abc", inner, 0),
                0
            );
            table.release(120, 1);
            assert_eq!(table.active(), 1);
            assert_eq!(
                table.compression_input(Op::CompressionFinish as i64, b"", inner, 0),
                STATE
            );
            assert_eq!(
                table.compression_input(Op::CompressionFinish as i64, b"", outer, 0),
                0
            );
            assert_eq!(
                table.compression_input(Op::CompressionFinish as i64, b"", outer, 0),
                STATE
            );
            assert_eq!(
                table.compression_input(Op::CompressionClose as i64, b"", outer, 0),
                0
            );
            assert_eq!(table.active(), 0);
        }
    }

    #[test]
    fn brotli_requires_an_exact_stream_and_keeps_output_within_both_budgets() {
        let mut enc = CompressorWriter::new(Vec::new(), 4096, 4, 20);
        let plain = [b'a'; 8193];
        enc.write_all(&plain).unwrap();
        let wire = enc.finish().unwrap();
        let mut trailing = wire.clone();
        trailing.push(0);
        for (data, limit, budget, expected) in [
            (wire.as_slice(), 8193_i64, 8193_i64, 8193),
            (wire.as_slice(), 8192, 8192, LIMIT),
            (wire.as_slice(), 8193, 3, FULL),
            (&wire[..wire.len() - 1], 8193, 8193, INVALID),
            (&trailing[..], 8193, 8193, INVALID),
        ] {
            let mut t = FileTable::default();
            let id = t.compression_input(Op::BrotliDecode as i64, b"", limit, 7);
            assert_eq!(
                t.compression_input(Op::CompressionBudget as i64, &budget.to_le_bytes(), id, 0),
                0
            );
            t.compression_input(Op::CompressionUpdate as i64, data, id, 0);
            let finish = t.compression_input(Op::CompressionFinish as i64, b"", id, 0);
            let status = if finish < 0 {
                finish
            } else {
                t.compression_input(Op::CompressionAvailable as i64, b"", id, 0)
            };
            assert_eq!(status, expected);
            assert!(t.slot_mut::<Streams>().0[&id].1.output.data.capacity() <= budget as usize);
        }
    }

    #[test]
    fn zstd_validates_checksum_truncation_and_skippable_frames() {
        let reference = compress_to_vec(&b"trout"[..], CompressionLevel::Fastest);
        for (wire, expected) in [
            (reference.clone(), 0),
            (reference[..reference.len() - 1].to_vec(), INVALID),
            (
                {
                    let mut wire = reference.clone();
                    *wire.last_mut().unwrap() ^= 1;
                    wire
                },
                CHECKSUM,
            ),
            (
                [
                    &[0x50, 0x2a, 0x4d, 0x18, 3, 0, 0, 0, 1, 2, 3][..],
                    &reference,
                ]
                .concat(),
                0,
            ),
        ] {
            let mut table = FileTable::default();
            let id = table.compression_input(Op::ZstdDecode as i64, b"", 5, 8);
            for byte in wire.chunks(1) {
                table.compression_input(Op::CompressionUpdate as i64, byte, id, 0);
            }
            assert_eq!(
                table.compression_input(Op::CompressionFinish as i64, b"", id, 0),
                expected
            );
            if expected == 0 {
                let mut buf = [0; 5];
                assert_eq!(table.compression_read(id, &mut buf), 5);
                assert_eq!(&buf, b"trout");
            }
        }
    }
}
