use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

use crossbeam_channel::{Receiver, Sender, unbounded};
use memchr::memchr;
use thiserror::Error;

use super::{
    document::{BinaryDocument, ByteRange, DocumentError},
    search::PatternError,
};

const FRAME_CHUNK_SIZE: u64 = 4 * 1024 * 1024;
const FRAME_BATCH_SIZE: usize = 256;
const MAX_FRAMES: usize = 1_000_000;
const MAX_CANDIDATES: usize = 4_000_000;
const MAX_SYNC_LEN: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BytePattern {
    pub bytes: Vec<u8>,
    pub mask: Vec<u8>,
}

impl BytePattern {
    #[doc = "判断模式在指定位置是否与数据匹配。"]
    fn matches_at(&self, data: &[u8], start: usize) -> bool {
        self.bytes
            .iter()
            .zip(&self.mask)
            .enumerate()
            .all(|(index, (byte, mask))| data[start + index] & mask == byte & mask)
    }
}

#[doc = "解析支持 `??` 通配的十六进制同步码。"]
pub fn parse_mask_pattern(input: &str) -> Result<BytePattern, PatternError> {
    let compact: String = input
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect();
    if compact.is_empty() {
        return Err(PatternError::Empty);
    }
    if !compact.len().is_multiple_of(2) || !compact.is_ascii() {
        return Err(PatternError::InvalidByte(compact));
    }
    let mut bytes = Vec::with_capacity(compact.len() / 2);
    let mut mask = Vec::with_capacity(compact.len() / 2);
    for index in (0..compact.len()).step_by(2) {
        let pair = &compact[index..index + 2];
        if pair == "??" {
            bytes.push(0);
            mask.push(0x00);
            continue;
        }
        match u8::from_str_radix(pair, 16) {
            Ok(byte) => {
                bytes.push(byte);
                mask.push(0xFF);
            }
            Err(_) => return Err(PatternError::InvalidByte(pair.to_owned())),
        }
    }
    Ok(BytePattern { bytes, mask })
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FrameRule {
    pub sync: BytePattern,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum FrameRuleError {
    #[error("同步码至少需要一个确定的字节")]
    WildcardOnlySync,
    #[error("同步码最长 {MAX_SYNC_LEN} 字节")]
    SyncTooLong,
}

impl FrameRule {
    #[doc = "校验帧规则参数，避免切分阶段出现无意义的扫描。"]
    pub fn validate(&self) -> Result<(), FrameRuleError> {
        if self.sync.mask.iter().all(|mask| *mask == 0x00) {
            return Err(FrameRuleError::WildcardOnlySync);
        }
        if self.sync.bytes.len() > MAX_SYNC_LEN {
            return Err(FrameRuleError::SyncTooLong);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrameStatus {
    Ok,
    BadLength,
    Truncated,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameIndex {
    pub start: u64,
    pub len: u64,
    pub status: FrameStatus,
}

#[derive(Debug)]
pub enum FrameEvent {
    Progress { scanned: u64, total: u64 },
    Frames(Vec<FrameIndex>),
    Finished { frame_count: usize, truncated: bool },
    Cancelled,
    Failed(String),
}

pub struct FrameTask {
    receiver: Receiver<FrameEvent>,
    cancelled: Arc<AtomicBool>,
}

impl FrameTask {
    pub fn try_iter(&self) -> crossbeam_channel::TryIter<'_, FrameEvent> {
        self.receiver.try_iter()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

#[doc = "在后台线程中按帧规则切分文档，结果分批通过事件通道返回。"]
pub fn start_frame_analysis(
    document: Arc<BinaryDocument>,
    rule: FrameRule,
    scope: ByteRange,
) -> FrameTask {
    let (sender, receiver) = unbounded();
    let cancelled = Arc::new(AtomicBool::new(false));
    let worker_cancelled = Arc::clone(&cancelled);
    thread::Builder::new()
        .name("bes-frame".to_owned())
        .spawn(move || run_frame_analysis(document, rule, scope, worker_cancelled, sender))
        .expect("failed to spawn frame thread");
    FrameTask {
        receiver,
        cancelled,
    }
}

fn run_frame_analysis(
    document: Arc<BinaryDocument>,
    rule: FrameRule,
    scope: ByteRange,
    cancelled: Arc<AtomicBool>,
    sender: Sender<FrameEvent>,
) {
    let mut batch = Vec::with_capacity(FRAME_BATCH_SIZE);
    let result = split_frames(
        &document,
        &rule,
        scope,
        &cancelled,
        SplitLimits::DEFAULT,
        |frame| {
            batch.push(frame);
            if batch.len() == FRAME_BATCH_SIZE {
                let _ = sender.send(FrameEvent::Frames(std::mem::take(&mut batch)));
            }
        },
        |scanned, total| {
            let _ = sender.send(FrameEvent::Progress { scanned, total });
        },
    );
    match result {
        Ok(SplitOutcome::Completed {
            frame_count,
            truncated,
        }) => {
            if !batch.is_empty() {
                let _ = sender.send(FrameEvent::Frames(batch));
            }
            let _ = sender.send(FrameEvent::Finished {
                frame_count,
                truncated,
            });
        }
        Ok(SplitOutcome::Cancelled) => {
            let _ = sender.send(FrameEvent::Cancelled);
        }
        Err(error) => {
            let _ = sender.send(FrameEvent::Failed(error.to_string()));
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct SplitLimits {
    max_frames: usize,
    max_candidates: usize,
}

impl SplitLimits {
    const DEFAULT: Self = Self {
        max_frames: MAX_FRAMES,
        max_candidates: MAX_CANDIDATES,
    };
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SplitOutcome {
    Completed { frame_count: usize, truncated: bool },
    Cancelled,
}

#[doc = "按帧规则顺序切分文档，逐帧回调并上报扫描进度。"]
fn split_frames(
    document: &BinaryDocument,
    rule: &FrameRule,
    scope: ByteRange,
    cancelled: &AtomicBool,
    limits: SplitLimits,
    mut on_frame: impl FnMut(FrameIndex),
    mut on_progress: impl FnMut(u64, u64),
) -> Result<SplitOutcome, DocumentError> {
    let limit = scope
        .end()
        .unwrap_or_else(|| document.len())
        .min(document.len());
    let start = scope.start.min(limit);
    let total = limit - start;
    let overlap = (rule.sync.bytes.len() as u64).saturating_sub(1);
    let mut frame_count = 0;
    let mut candidates = 0;
    let mut truncated = false;
    let mut frame_start = None;
    let mut offset = start;

    let Some(anchor) = rule.sync.mask.iter().position(|mask| *mask == 0xFF) else {
        return Ok(SplitOutcome::Completed {
            frame_count: 0,
            truncated: false,
        });
    };

    'chunks: while offset < limit {
        if cancelled.load(Ordering::Relaxed) {
            return Ok(SplitOutcome::Cancelled);
        }
        let primary_end = (offset + FRAME_CHUNK_SIZE).min(limit);
        let read_len = (primary_end - offset + overlap).min(limit - offset);
        let bytes = document.read(ByteRange::new(offset, read_len))?;
        let mut search_from = 0;
        while let Some(relative) = find_sync(&bytes, &rule.sync, anchor, search_from) {
            let hit = offset + relative as u64;
            if hit >= primary_end {
                break;
            }
            search_from = relative + 1;
            candidates += 1;
            if candidates > limits.max_candidates {
                truncated = true;
                break 'chunks;
            }
            if let Some(previous) = frame_start {
                if frame_count >= limits.max_frames {
                    truncated = true;
                    break 'chunks;
                }
                on_frame(FrameIndex {
                    start: previous,
                    len: hit - previous,
                    status: FrameStatus::Ok,
                });
                frame_count += 1;
            }
            frame_start = Some(hit);
        }
        offset = primary_end;
        on_progress(offset - start, total);
    }

    if !truncated && let Some(frame_start) = frame_start {
        if frame_count < limits.max_frames {
            on_frame(FrameIndex {
                start: frame_start,
                len: limit - frame_start,
                status: FrameStatus::Ok,
            });
            frame_count += 1;
        } else {
            truncated = true;
        }
    }

    Ok(SplitOutcome::Completed {
        frame_count,
        truncated,
    })
}

#[doc = "自动检测同步码时最多采样的字节数，均分到文件开头、中间和结尾。"]
pub const SYNC_DETECT_SAMPLE: u64 = 8 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub struct SyncDetection {
    pub bytes: Vec<u8>,
    pub hits: u64,
    pub gap_cv: f64,
}

#[doc = "在文件内分散采样，按命中规律性推断同步码候选，外层帧头排在前面；未找到明显候选时返回空列表。"]
pub fn detect_sync(
    document: &BinaryDocument,
    sample_limit: u64,
) -> Result<Vec<SyncDetection>, DocumentError> {
    let sample = read_sample(document, sample_limit)?;
    if sample.len() < DETECT_MIN_SAMPLE {
        return Ok(Vec::new());
    }
    Ok(detect_sync_in(&sample))
}

#[doc = "把采样额度均分到文件开头、中间和结尾：只看文件头容易把后续会变化的字节误判成固定值。"]
fn read_sample(document: &BinaryDocument, sample_limit: u64) -> Result<Vec<u8>, DocumentError> {
    let len = document.len();
    if len <= sample_limit {
        return document.read(ByteRange::new(0, len));
    }
    const WINDOWS: u64 = 3;
    let window_len = sample_limit / WINDOWS;
    if window_len == 0 {
        return document.read(ByteRange::new(0, len));
    }
    let mut sample = Vec::with_capacity((window_len * WINDOWS) as usize);
    for index in 0..WINDOWS {
        let start = if index + 1 == WINDOWS {
            len - window_len
        } else {
            index * (len - window_len) / (WINDOWS - 1)
        };
        sample.extend_from_slice(&document.read(ByteRange::new(start, window_len))?);
    }
    Ok(sample)
}

#[derive(Clone, Copy, Debug, Default)]
struct GapStats {
    count: u64,
    mean: f64,
    m2: f64,
}

impl GapStats {
    fn push(&mut self, gap: f64) {
        self.count += 1;
        let delta = gap - self.mean;
        self.mean += delta / self.count as f64;
        self.m2 += delta * (gap - self.mean);
    }

    #[doc = "返回命中间隔的变异系数，样本不足或无间隔时视为完全无规律。"]
    fn cv(&self) -> f64 {
        if self.count < 2 || self.mean <= 0.0 {
            return f64::INFINITY;
        }
        (self.m2 / (self.count - 1) as f64).sqrt() / self.mean
    }
}

// 同步码检测的调参常量：仅 detect_sync_in 使用。
const DETECT_MIN_SAMPLE: usize = 64;
const DETECT_CANDIDATES: usize = 16;
const DETECT_MIN_HITS: u64 = 3;
const DETECT_MAX_GAP_CV: f64 = 0.8;
#[doc = "命中数除以「间隔变异系数 + 该偏移」得到候选得分；偏移同时避免除零并压低间隔不规律的候选。"]
const DETECT_SCORE_OFFSET: f64 = 0.05;
#[doc = "命中数相对「字节相互独立」随机模型的显著度下限，用于滤掉全零填充这类常见片段。"]
const DETECT_MIN_Z_SCORE: f64 = 6.0;
const DETECT_SYNC_MAX_LEN: usize = 8;
#[doc = "某个后继字节占比达到该比例才并入同步码，否则视为长度字段这类变量字节。"]
const DETECT_EXTENSION_SHARE: f64 = 0.95;
#[doc = "命中数与最佳候选相差在该比例之内者，视为同一帧边界上的外层/内层帧头。"]
const DETECT_HIT_TOLERANCE: f64 = 0.01;
const DETECT_NESTED_WINDOW: usize = 8;
const DETECT_MAX_RESULTS: usize = 8;

#[doc = "先按相邻字节对统计候选，再逐轮延长到长度字段等变量字节之前，最后保留同一节奏的若干档（外层在前、内层在后）。"]
fn detect_sync_in(sample: &[u8]) -> Vec<SyncDetection> {
    let len = sample.len();
    if len < DETECT_MIN_SAMPLE {
        return Vec::new();
    }

    // 一次遍历同时统计相邻字节对的命中次数与命中间隔：间隔忽大忽小的字节对（例如连续重复字节）
    // 不会被选为候选，避免它们在出现次数上压过真正的同步码。
    let mut bigram_hits = vec![0u32; 1 << 16];
    let mut bigram_gaps = vec![GapStats::default(); 1 << 16];
    let mut bigram_previous = vec![u32::MAX; 1 << 16];
    for index in 0..len - 1 {
        let key = usize::from(u16::from_be_bytes([sample[index], sample[index + 1]]));
        bigram_hits[key] += 1;
        if bigram_previous[key] != u32::MAX {
            bigram_gaps[key].push((index - bigram_previous[key] as usize) as f64);
        }
        bigram_previous[key] = index as u32;
    }
    let mut ranked: Vec<(f64, u16)> = (0..=u16::MAX)
        .filter(|bigram| {
            let key = usize::from(*bigram);
            u64::from(bigram_hits[key]) >= DETECT_MIN_HITS
                && bigram_gaps[key].cv() <= DETECT_MAX_GAP_CV
        })
        .map(|bigram| {
            let key = usize::from(bigram);
            let score =
                u64::from(bigram_hits[key]) as f64 / (bigram_gaps[key].cv() + DETECT_SCORE_OFFSET);
            (score, bigram)
        })
        .collect();
    ranked.sort_unstable_by(|left, right| right.0.total_cmp(&left.0));
    ranked.truncate(DETECT_CANDIDATES);
    if ranked.is_empty() {
        return Vec::new();
    }

    let sentinel = usize::from(u8::MAX);
    let mut slot_of = vec![u8::MAX; 1 << 16];
    let mut prefixes: Vec<Vec<u8>> = Vec::with_capacity(ranked.len());
    for (slot, (_, bigram)) in ranked.iter().enumerate() {
        slot_of[usize::from(*bigram)] = slot as u8;
        prefixes.push(bigram.to_be_bytes().to_vec());
    }

    // 逐轮延长：同步码之后的字节只要足够固定，就并入同步码，直到长度字段这类变量字节为止。
    while prefixes
        .iter()
        .any(|prefix| prefix.len() < DETECT_SYNC_MAX_LEN)
    {
        let mut next_bytes = vec![0u32; prefixes.len() * 256];
        for index in 0..len - 2 {
            let slot = usize::from(
                slot_of[usize::from(u16::from_be_bytes([sample[index], sample[index + 1]]))],
            );
            if slot == sentinel {
                continue;
            }
            let prefix = &prefixes[slot];
            let prefix_len = prefix.len();
            if index + prefix_len >= len || prefix[2..] != sample[index + 2..index + prefix_len] {
                continue;
            }
            next_bytes[slot * 256 + usize::from(sample[index + prefix_len])] += 1;
        }
        let mut grew = false;
        for (slot, prefix) in prefixes.iter_mut().enumerate() {
            if prefix.len() >= DETECT_SYNC_MAX_LEN {
                continue;
            }
            let row = &next_bytes[slot * 256..slot * 256 + 256];
            let total: u64 = row.iter().map(|count| u64::from(*count)).sum();
            if total == 0 {
                continue;
            }
            let (byte, count) = row
                .iter()
                .enumerate()
                .max_by_key(|(_, count)| **count)
                .expect("row is not empty");
            if (*count as f64) < total as f64 * DETECT_EXTENSION_SHARE {
                continue;
            }
            prefix.push(byte as u8);
            grew = true;
        }
        if !grew {
            break;
        }
    }

    let mut hits = vec![0u64; prefixes.len()];
    let mut previous = vec![None::<usize>; prefixes.len()];
    let mut first = vec![usize::MAX; prefixes.len()];
    let mut gaps = vec![GapStats::default(); prefixes.len()];
    for index in 0..len - 1 {
        let slot = usize::from(
            slot_of[usize::from(u16::from_be_bytes([sample[index], sample[index + 1]]))],
        );
        if slot == sentinel {
            continue;
        }
        let prefix = &prefixes[slot];
        let prefix_len = prefix.len();
        if index + prefix_len > len || prefix[2..] != sample[index + 2..index + prefix_len] {
            continue;
        }
        if first[slot] == usize::MAX {
            first[slot] = index;
        }
        hits[slot] += 1;
        if let Some(previous_hit) = previous[slot] {
            gaps[slot].push((index - previous_hit) as f64);
        }
        previous[slot] = Some(index);
    }

    let mut unigrams = [0u64; 256];
    for byte in sample {
        unigrams[usize::from(*byte)] += 1;
    }

    let mut candidates: Vec<(SyncDetection, usize, f64)> = Vec::new();
    for (slot, prefix) in prefixes.iter().enumerate() {
        if hits[slot] < DETECT_MIN_HITS {
            continue;
        }
        let gap_cv = gaps[slot].cv();
        if gap_cv > DETECT_MAX_GAP_CV {
            continue;
        }
        // 与"字节相互独立"的随机模型比较命中次数：全零填充这类常见片段显著度不足，会被过滤掉。
        let mut expected = (len - prefix.len() + 1) as f64;
        for byte in prefix {
            expected *= unigrams[usize::from(*byte)] as f64 / len as f64;
        }
        if expected <= 0.0 {
            continue;
        }
        let z_score = (hits[slot] as f64 - expected) / expected.sqrt();
        if z_score < DETECT_MIN_Z_SCORE {
            continue;
        }
        let score = hits[slot] as f64 / (gap_cv + DETECT_SCORE_OFFSET);
        candidates.push((
            SyncDetection {
                bytes: prefix.clone(),
                hits: hits[slot],
                gap_cv,
            },
            first[slot],
            score,
        ));
    }

    // 先按间隔规律性挑出最可信的一档，再把命中次数与之相近（±1%）的候选当作同一条帧边界上的
    // 外层/内层帧头（例如 EB 90 与 1A CF FC 1D），按起点从早到晚依次给出，起点最早的即外层。
    let Some(best_hits) = candidates
        .iter()
        .max_by(|left, right| left.2.total_cmp(&right.2))
        .map(|(candidate, _, _)| candidate.hits)
    else {
        return Vec::new();
    };
    let lower = (best_hits as f64 * (1.0 - DETECT_HIT_TOLERANCE)).ceil() as u64;
    let upper = (best_hits as f64 * (1.0 + DETECT_HIT_TOLERANCE)).floor() as u64;
    let mut same_cadence: Vec<(SyncDetection, usize)> = candidates
        .into_iter()
        .filter(|(candidate, _, _)| (lower..=upper).contains(&candidate.hits))
        .map(|(candidate, first, _)| (candidate, first))
        .collect();
    same_cadence.sort_by_key(|(_, first)| *first);

    let outer_first = same_cadence.first().map_or(0, |(_, first)| *first);
    let mut results: Vec<SyncDetection> = Vec::new();
    for (candidate, first) in same_cadence {
        // 内层帧头紧跟在某个外层帧头之后若干字节内；再往后就是帧体内的固定片段，列出来没有意义。
        if first - outer_first > DETECT_NESTED_WINDOW {
            break;
        }
        // 被更长候选完全包含的片段（同一帧头的子串）没有区分价值，只保留第一条。
        if results
            .iter()
            .any(|kept| contains_bytes(&kept.bytes, &candidate.bytes))
        {
            continue;
        }
        results.push(candidate);
        if results.len() == DETECT_MAX_RESULTS {
            break;
        }
    }
    results
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.len() >= needle.len()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

fn find_sync(data: &[u8], pattern: &BytePattern, anchor: usize, from: usize) -> Option<usize> {
    let sync_len = pattern.bytes.len();
    let mut index = from;
    while index + sync_len <= data.len() {
        let found = memchr(pattern.bytes[anchor], &data[index + anchor..])?;
        let candidate = index + found;
        if candidate + sync_len > data.len() {
            return None;
        }
        if pattern.matches_at(data, candidate) {
            return Some(candidate);
        }
        index = candidate + 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use std::{io::Write, sync::atomic::AtomicBool};

    use tempfile::NamedTempFile;

    use super::{
        FRAME_CHUNK_SIZE, FrameIndex, FrameRule, FrameRuleError, FrameStatus, SYNC_DETECT_SAMPLE,
        SplitLimits, SplitOutcome, detect_sync, detect_sync_in, parse_mask_pattern, split_frames,
    };
    use crate::eframe_app::{BinaryDocument, ByteRange};

    fn rule() -> FrameRule {
        FrameRule {
            sync: parse_mask_pattern("AA 55").unwrap(),
        }
    }

    fn frame_bytes(payload: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0xAA, 0x55];
        bytes.extend_from_slice(payload);
        bytes
    }

    fn file_with(data: &[u8]) -> NamedTempFile {
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(data).unwrap();
        file.flush().unwrap();
        file
    }

    fn split_with(
        file: &NamedTempFile,
        rule: &FrameRule,
        limits: SplitLimits,
    ) -> (Vec<FrameIndex>, SplitOutcome) {
        let document = BinaryDocument::open(file.path()).unwrap();
        let mut frames = Vec::new();
        let outcome = split_frames(
            &document,
            rule,
            ByteRange::new(0, document.len()),
            &AtomicBool::new(false),
            limits,
            |frame| frames.push(frame),
            |_, _| {},
        )
        .unwrap();
        (frames, outcome)
    }

    fn split(file: &NamedTempFile, rule: &FrameRule) -> Vec<FrameIndex> {
        let (frames, outcome) = split_with(file, rule, SplitLimits::DEFAULT);
        assert_eq!(
            outcome,
            SplitOutcome::Completed {
                frame_count: frames.len(),
                truncated: false,
            }
        );
        frames
    }

    #[test]
    fn parses_sync_pattern_with_wildcards() {
        let pattern = parse_mask_pattern("aa ?? 01").unwrap();
        assert_eq!(pattern.bytes, [0xAA, 0x00, 0x01]);
        assert_eq!(pattern.mask, [0xFF, 0x00, 0xFF]);
    }

    #[test]
    fn rejects_invalid_sync_patterns() {
        assert!(parse_mask_pattern("A").is_err());
        assert!(parse_mask_pattern("5G").is_err());
        assert!(parse_mask_pattern("   ").is_err());
        assert!(parse_mask_pattern("阿a").is_err());
    }

    #[test]
    fn rejects_invalid_rules() {
        assert!(rule().validate().is_ok());

        let mut wildcard = rule();
        wildcard.sync = parse_mask_pattern("??").unwrap();
        assert_eq!(wildcard.validate(), Err(FrameRuleError::WildcardOnlySync));

        let mut long = rule();
        long.sync = parse_mask_pattern(&"AA ".repeat(33)).unwrap();
        assert_eq!(long.validate(), Err(FrameRuleError::SyncTooLong));
    }

    #[test]
    fn splits_frames_between_sync_codes() {
        let data = [
            frame_bytes(&[0x01; 4]),
            frame_bytes(&[]),
            frame_bytes(&[0x02; 10]),
        ]
        .concat();
        let file = file_with(&data);

        let frames = split(&file, &rule());

        assert_eq!(frames.len(), 3);
        assert_eq!(
            (frames[0].start, frames[0].len, frames[0].status),
            (0, 6, FrameStatus::Ok)
        );
        assert_eq!(
            (frames[1].start, frames[1].len, frames[1].status),
            (6, 2, FrameStatus::Ok)
        );
        assert_eq!(
            (frames[2].start, frames[2].len, frames[2].status),
            (8, 12, FrameStatus::Ok)
        );
    }

    #[test]
    fn treats_each_sync_code_as_a_frame_boundary() {
        let file = file_with(&frame_bytes(&[0x01, 0xAA, 0x55, 0x02]));

        let frames = split(&file, &rule());

        assert_eq!(frames.len(), 2);
        assert_eq!((frames[0].start, frames[0].len), (0, 3));
        assert_eq!((frames[1].start, frames[1].len), (3, 3));
    }

    #[test]
    fn ignores_bytes_before_the_first_sync_code() {
        let mut data = vec![0x00, 0x01, 0x02];
        data.extend_from_slice(&frame_bytes(&[0x07; 4]));
        let file = file_with(&data);

        let frames = split(&file, &rule());

        assert_eq!(frames.len(), 1);
        assert_eq!((frames[0].start, frames[0].len), (3, 6));
    }

    #[test]
    fn last_frame_extends_to_end_of_file() {
        let mut data = frame_bytes(&[0x03; 2]);
        data.extend_from_slice(&frame_bytes(&[0x09; 3]));
        let file = file_with(&data);

        let frames = split(&file, &rule());

        assert_eq!(frames.len(), 2);
        assert_eq!(
            (frames[1].start, frames[1].len, frames[1].status),
            (4, 5, FrameStatus::Ok)
        );
        assert_eq!(frames[1].start + frames[1].len, data.len() as u64);
    }

    #[test]
    fn finds_sync_code_across_chunk_boundary() {
        let boundary = FRAME_CHUNK_SIZE as usize;
        let mut data = vec![0; boundary - 1];
        data.extend_from_slice(&[0xAA, 0x55, 1, 2, 3, 0xAA, 0x55, 4]);
        let file = file_with(&data);

        let frames = split(&file, &rule());

        assert_eq!(frames.len(), 2);
        assert_eq!((frames[0].start, frames[0].len), ((boundary - 1) as u64, 5));
        assert_eq!((frames[1].start, frames[1].len), ((boundary + 4) as u64, 3));
    }

    #[test]
    fn treats_empty_file_and_no_match_as_zero_frames() {
        assert!(split(&file_with(&[]), &rule()).is_empty());
        assert!(split(&file_with(&[0x11; 64]), &rule()).is_empty());
    }

    #[test]
    fn honours_frame_and_candidate_limits() {
        let file = file_with(&[frame_bytes(&[]), frame_bytes(&[]), frame_bytes(&[])].concat());
        let (frames, outcome) = split_with(
            &file,
            &rule(),
            SplitLimits {
                max_frames: 2,
                ..SplitLimits::DEFAULT
            },
        );
        assert_eq!(frames.len(), 2);
        assert_eq!(
            outcome,
            SplitOutcome::Completed {
                frame_count: 2,
                truncated: true,
            }
        );

        let bad = file_with(&[0xAA, 0x55, 0, 0xAA, 0x55, 0, 0xAA, 0x55, 0]);
        let (frames, outcome) = split_with(
            &bad,
            &rule(),
            SplitLimits {
                max_candidates: 2,
                ..SplitLimits::DEFAULT
            },
        );
        assert_eq!(frames.len(), 1);
        assert!(frames.iter().all(|frame| frame.status == FrameStatus::Ok));
        assert_eq!(
            outcome,
            SplitOutcome::Completed {
                frame_count: 1,
                truncated: true,
            }
        );
    }

    fn pseudo_random(len: usize, seed: u32) -> Vec<u8> {
        (0..len)
            .map(|index| {
                let mut value =
                    (index as u32).wrapping_mul(0x9E37_79B9) ^ seed.wrapping_mul(0x85EB_CA6B);
                value ^= value >> 15;
                value = value.wrapping_mul(0x2C1B_3C6D);
                value ^= value >> 12;
                (value >> 8) as u8
            })
            .collect()
    }

    fn sample_frames(sync: &[u8]) -> Vec<u8> {
        let mut data = Vec::new();
        for index in 0..40u32 {
            data.extend_from_slice(sync);
            data.push(index as u8);
            data.extend_from_slice(&pseudo_random(200 + (index as usize % 37), index + 1));
        }
        data
    }

    #[test]
    fn detects_two_byte_sync_code() {
        let detected = detect_sync_in(&sample_frames(&[0xAA, 0x55]));

        assert_eq!(detected[0].bytes, [0xAA, 0x55]);
        assert_eq!(detected[0].hits, 40);
    }

    #[test]
    fn extends_sync_code_up_to_the_variable_length_field() {
        let sync = [0x1A, 0xCF, 0xFC, 0x1D];
        let mut data = Vec::new();
        for index in 0..40usize {
            let frame_len = (200 + index % 23) as u16;
            data.extend_from_slice(&sync);
            data.extend_from_slice(&frame_len.to_le_bytes());
            data.extend_from_slice(&pseudo_random(160, index as u32 + 1));
        }

        let detected = detect_sync_in(&data);

        assert_eq!(detected[0].bytes, sync);
        assert_eq!(detected[0].hits, 40);
    }

    #[test]
    fn rejects_random_and_constant_runs() {
        assert!(detect_sync_in(&pseudo_random(1024 * 1024, 7)).is_empty());
        assert!(detect_sync_in(&vec![0x00; 64 * 1024]).is_empty());
    }

    #[test]
    fn detects_sync_code_through_document_sampling() {
        let file = file_with(&sample_frames(&[0xAA, 0x55]));
        let document = BinaryDocument::open(file.path()).unwrap();

        let detected = detect_sync(&document, SYNC_DETECT_SAMPLE).expect("sampling succeeds");

        assert_eq!(detected[0].bytes, [0xAA, 0x55]);
    }

    #[test]
    fn finds_sync_code_among_repeated_byte_runs() {
        let mut data = Vec::new();
        for index in 0..40u8 {
            data.extend_from_slice(&[0x1A, 0xCF, 0xFC, 0x1D, index]);
            // 负载是大段重复字节，让 XX XX 这类字节对的出现次数远高于同步码
            for value in 0..8u8 {
                data.extend(std::iter::repeat_n(value, 96));
            }
        }

        let detected = detect_sync_in(&data);

        assert_eq!(detected[0].bytes, [0x1A, 0xCF, 0xFC, 0x1D]);
    }

    #[test]
    fn stops_extending_before_bytes_that_vary_across_frames() {
        let mut data = Vec::new();
        for index in 0..40usize {
            // 九成帧在帧头之后是 0x00，一成是别的值：同步码不应把 0x00 吞进去
            let marker = if index % 10 == 0 { 0x7F } else { 0x00 };
            data.extend_from_slice(&[0x1A, 0xCF, 0xFC, 0x1D, marker]);
            data.extend_from_slice(&pseudo_random(120, index as u32 + 1));
        }

        let detected = detect_sync_in(&data);

        assert_eq!(detected[0].bytes, [0x1A, 0xCF, 0xFC, 0x1D]);
    }

    #[test]
    fn sampling_covers_the_head_middle_and_tail() {
        let data: Vec<u8> = (0..300u32).map(|value| value as u8).collect();
        let file = file_with(&data);
        let document = BinaryDocument::open(file.path()).unwrap();

        let sample = super::read_sample(&document, 60).unwrap();

        assert_eq!(sample.len(), 60);
        assert_eq!(&sample[..20], &data[..20]);
        assert_eq!(&sample[20..40], &data[140..160]);
        assert_eq!(&sample[40..], &data[280..]);
    }

    #[test]
    fn prefers_the_outermost_header_with_the_same_cadence() {
        let mut data = Vec::new();
        for index in 0..40u8 {
            // 外层帧头 EB 90 + 两字节变化字段 + 内层帧头 1A CF FC 1D，
            // 帧体中部再放一段每帧都出现的固定字节（不应出现在候选里）
            data.extend_from_slice(&[
                0xEB,
                0x90,
                index,
                index.wrapping_mul(7),
                0x1A,
                0xCF,
                0xFC,
                0x1D,
            ]);
            data.extend_from_slice(&pseudo_random(40, index as u32 + 1));
            data.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
            data.extend_from_slice(&pseudo_random(40, index as u32 + 41));
        }

        let detected = detect_sync_in(&data);

        assert_eq!(detected[0].bytes, [0xEB, 0x90]);
        assert_eq!(detected[0].hits, 40);
        assert_eq!(detected[1].bytes, [0x1A, 0xCF, 0xFC, 0x1D]);
        assert_eq!(
            detected.len(),
            2,
            "帧体里的固定片段不应进入候选：{detected:?}"
        );
    }

    #[test]
    fn cancel_stops_analysis() {
        let file = file_with(&frame_bytes(&[0x01; 8]));
        let document = BinaryDocument::open(file.path()).unwrap();
        let mut frames = Vec::new();

        let outcome = split_frames(
            &document,
            &rule(),
            ByteRange::new(0, document.len()),
            &AtomicBool::new(true),
            SplitLimits::DEFAULT,
            |frame| frames.push(frame),
            |_, _| {},
        )
        .unwrap();

        assert_eq!(outcome, SplitOutcome::Cancelled);
        assert!(frames.is_empty());
    }
}
