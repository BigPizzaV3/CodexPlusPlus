//! 小鲸鱼全机索引与当前会话共用逐片游标。预算按解压后的字节计算，父片截止后沿用累计基线。
use crate::rollout::{self, History, Segment, SegmentPrefix};
use crate::usage_history::OversizedRow;
use crate::whale_history::Tokens;
use anyhow::ensure;
use codex_plus_core::rollout_read_cache::{RolloutStamp, prefix_signature};
use serde_json::Value;
use std::fs::{self, File};
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

const MAX_LINE: usize = 256 * 1024;

// 用量只需要少量字段。大工具输出和图片仍是有效的一条记录，按原始字节推进分片截止位置。
#[derive(Default)]
struct LineBuffer {
    bytes: Vec<u8>,
    oversized: Option<OversizedRow>,
    has_content: bool,
}

impl LineBuffer {
    fn push(&mut self, part: &[u8], compressed: bool) -> anyhow::Result<()> {
        self.has_content |= part.iter().any(|byte| !byte.is_ascii_whitespace());
        if let Some(row) = &mut self.oversized {
            row.extend(part)?;
        } else if self.bytes.len() + part.len() > MAX_LINE {
            let mut row = OversizedRow::new(&self.bytes, compressed)?;
            row.extend(part)?;
            self.oversized = Some(row);
            self.bytes.clear();
        } else {
            self.bytes.extend_from_slice(part);
        }
        Ok(())
    }

    fn project(
        &mut self,
        path: &Path,
        end: u64,
        stamp: RolloutStamp,
        id: &str,
    ) -> anyhow::Result<usize> {
        let Some(mut row) = self.oversized.take() else {
            return Ok(self.bytes.len());
        };
        if self.has_content {
            self.bytes = row.finish(path, end, Some(stamp.identity), id, |_| false)?;
        }
        Ok(row.bytes.try_into()?)
    }

    fn is_pending(&self) -> bool {
        !self.bytes.is_empty() || self.oversized.is_some()
    }
}

#[derive(Default)]
pub(crate) struct UsageStream {
    sources: Vec<(Segment, RolloutStamp)>,
    id: String,
    position: usize,
    offset: u64,
    signature: u64,
    decoder: Option<zstd::stream::read::Decoder<'static, BufReader<File>>>,
    prefix: Option<SegmentPrefix>,
    line: LineBuffer,
    previous: Option<Tokens>,
    continuation: bool,
    pub catching_up: bool,
    pub incomplete: bool,
}

fn open_source(path: &Path) -> anyhow::Result<File> {
    let before = fs::symlink_metadata(path)?;
    ensure!(
        before.is_file() && fs::canonicalize(path)? == path,
        "会话文件路径已变更"
    );
    let file = File::open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let opened = file.metadata()?;
        ensure!(
            (before.dev(), before.ino()) == (opened.dev(), opened.ino()),
            "会话文件已替换"
        );
    }
    ensure!(fs::canonicalize(path)? == path, "会话文件路径已变更");
    Ok(file)
}

impl UsageStream {
    /// 返回 true 时调用方同步丢弃旧汇总。只有明文叶片可从原始字节偏移追加。
    pub fn prepare(
        &mut self,
        id: &str,
        leaf: &Path,
        resolve: impl FnOnce() -> anyhow::Result<History>,
    ) -> anyhow::Result<bool> {
        if self.id == id && self.sources.last().is_some_and(|(seg, _)| seg.path == leaf) {
            let mut reusable = true;
            for (segment, previous) in &mut self.sources {
                let mut file = open_source(&segment.path)?;
                let stamp = RolloutStamp::read(&file)?;
                if stamp == *previous {
                    continue;
                }
                if segment.path == leaf
                    && !rollout::compressed(leaf)
                    && previous.identity == stamp.identity
                    && stamp.len > previous.len
                    && stamp.modified >= previous.modified
                    && prefix_signature(&mut file, previous.len)? == self.signature
                {
                    self.signature = prefix_signature(&mut file, stamp.len)?;
                    *previous = stamp;
                    self.catching_up = true;
                } else {
                    reusable = false;
                    break;
                }
            }
            if reusable {
                return Ok(false);
            }
        }
        let history = resolve()?;
        history.require_complete()?;
        let mut sources = Vec::new();
        let mut signature = 0;
        for segment in history.segments {
            let mut file = open_source(&segment.path)?;
            let stamp = RolloutStamp::read(&file)?;
            if segment.path == leaf && !rollout::compressed(leaf) {
                signature = prefix_signature(&mut file, stamp.len)?;
            }
            sources.push((segment, stamp));
        }
        ensure!(!sources.is_empty(), "未找到会话正文");
        *self = Self {
            sources,
            signature,
            id: id.to_owned(),
            catching_up: true,
            ..Self::default()
        };
        Ok(true)
    }

    pub fn parents(&self) -> impl Iterator<Item = &Path> {
        self.sources
            .iter()
            .take(self.sources.len().saturating_sub(1))
            .map(|(segment, _)| segment.path.as_path())
    }

    pub fn leaf_stamp(&self) -> Option<RolloutStamp> {
        self.sources.last().map(|(_, stamp)| *stamp)
    }

    pub fn has_pending_line(&self) -> bool {
        self.line.is_pending()
    }

    pub fn decoding(&self) -> bool {
        self.decoder.is_some()
    }

    pub fn compressed(&self) -> bool {
        self.sources
            .get(self.position)
            .is_some_and(|(segment, _)| rollout::compressed(&segment.path))
    }

    pub fn read(
        &mut self,
        budget: u64,
        mut accept: impl FnMut(&Value, Option<Tokens>),
    ) -> anyhow::Result<u64> {
        let mut consumed = 0;
        while self.catching_up && consumed < budget {
            let (segment, stamp) = &self.sources[self.position];
            let is_parent = self.position + 1 < self.sources.len();
            let compressed = rollout::compressed(&segment.path);
            let limit = segment
                .end_byte
                .unwrap_or(u64::MAX)
                .saturating_sub(self.offset);
            let allowed = (budget - consumed).min(limit);
            let prefix = self.prefix.get_or_insert_with(|| segment.prefix());
            let mut bytes = Vec::new();
            let mut file = open_source(&segment.path)?;
            ensure!(RolloutStamp::read(&file)? == *stamp, "读取时会话文件已变更");
            let eof = if compressed {
                if self.decoder.is_none() {
                    self.decoder = Some(zstd::stream::read::Decoder::new(file.try_clone()?)?);
                }
                self.decoder
                    .as_mut()
                    .unwrap()
                    .take(allowed)
                    .read_to_end(&mut bytes)?;
                (bytes.len() as u64) < allowed
            } else {
                file.seek(SeekFrom::Start(self.offset))?;
                (&file).take(allowed).read_to_end(&mut bytes)?;
                self.offset + bytes.len() as u64 >= stamp.len
            };
            ensure!(RolloutStamp::read(&file)? == *stamp, "读取时会话文件已变更");
            let mut line_end = self.offset;
            self.offset += bytes.len() as u64;
            consumed += bytes.len() as u64;
            let at_end = eof || segment.end_byte == Some(self.offset);
            let trailing =
                (bytes.is_empty() && at_end && self.line.is_pending()).then_some(&[][..]);
            for part in bytes.split_inclusive(|byte| *byte == b'\n').chain(trailing) {
                if prefix.complete() {
                    break;
                }
                line_end += part.len() as u64;
                self.line.push(part, compressed)?;
                if part.last() != Some(&b'\n') && !(at_end && (is_parent || compressed)) {
                    continue;
                }
                if is_parent && part.last() != Some(&b'\n') && !eof {
                    let at_file_end = match &mut self.decoder {
                        Some(decoder) => decoder.read(&mut [0])? == 0,
                        None => self.offset == stamp.len,
                    };
                    ensure!(at_file_end, "历史分片的字节截止点不在完整记录边界");
                }
                let len = self
                    .line
                    .project(&segment.path, line_end, *stamp, &self.id)?;
                if !self.line.has_content {
                    prefix.advance_bytes(len)?;
                } else if let Ok(row) = serde_json::from_slice::<Value>(&self.line.bytes) {
                    if prefix.include_event(&self.id, &row, len)? {
                        if row["type"] == "session_meta"
                            && !row["payload"]["history_base"].is_null()
                        {
                            ensure!(self.position > 0, "会话缺少前序分片");
                            self.continuation = true;
                        }
                        let delta = if row["type"] == "event_msg"
                            && row["payload"]["type"] == "token_count"
                        {
                            let info = &row["payload"]["info"];
                            usage_delta(
                                info,
                                &mut self.previous,
                                &mut self.continuation,
                                &mut self.incomplete,
                            )
                        } else {
                            None
                        };
                        accept(&row, delta);
                    }
                } else {
                    ensure!(!is_parent, "前序分片包含无效记录");
                    self.incomplete = true;
                }
                self.line.bytes.clear();
                self.line.has_content = false;
            }
            if !prefix.complete() && !at_end {
                break;
            }
            prefix.finish()?;
            self.decoder = None;
            if !is_parent {
                self.catching_up = false;
                break;
            }
            ensure!(!self.has_pending_line(), "历史分片截止位置不完整");
            self.position += 1;
            self.offset = 0;
            self.prefix = None;
        }
        Ok(consumed)
    }
}

// 续接首笔可能延续累计值，也可能在分片处重置。缺少可信的重置依据时不发布完整数值。
fn usage_delta(
    info: &Value,
    previous: &mut Option<Tokens>,
    continuation: &mut bool,
    incomplete: &mut bool,
) -> Option<Tokens> {
    let Some(next) = Tokens::parse(&info["total_token_usage"]) else {
        // 单独的限额快照没有用量。存在计量字段但读不到累计数时，不能确认分片基线。
        *incomplete |= !info["total_token_usage"].is_null() || !info["last_token_usage"].is_null();
        return None;
    };
    let before = previous.replace(next);
    let last = Tokens::parse(&info["last_token_usage"]);
    // 推理量、缓存量是输出和输入的子集，旧记录的本次用量可能没有这些字段。
    let entire_total_is_new = last.is_some_and(|value| {
        value.input_tokens == next.input_tokens && value.output_tokens == next.output_tokens
    });
    let carried = std::mem::take(continuation);
    let Some(before) = before else {
        if carried && next.total_tokens > 0 && !entire_total_is_new {
            *incomplete = true;
            return None;
        }
        return Some(next);
    };
    let decreased =
        next.input_tokens < before.input_tokens || next.output_tokens < before.output_tokens;
    let difference = next.delta(before);
    if carried
        && (decreased
            || last.is_some_and(|value| {
                difference.total_tokens > 0
                    && (value.input_tokens > difference.input_tokens
                        || value.output_tokens > difference.output_tokens)
            }))
    {
        if entire_total_is_new {
            return Some(next);
        }
        *incomplete = true;
        return None;
    }
    Some(if decreased {
        last.unwrap_or(next)
    } else {
        difference
    })
}
