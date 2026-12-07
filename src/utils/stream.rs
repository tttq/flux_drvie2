//! 流式读写工具：云端范围流、进度计数 Reader、AsyncRead -> Stream 适配。

use crate::storage::traits::StorageProvider;
use crate::utils::error::StorageError;
use bytes::Bytes;
use futures::stream::Stream;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, ReadBuf};

/// 把云盘的 `read_range` 包装成按分片推进的字节流。
///
/// `end` 为 `None` 时读取到文件结束；分片大小决定单次请求的体量。
pub fn range_stream(
    provider: Arc<dyn StorageProvider>,
    file_id: String,
    start: u64,
    end: Option<u64>,
    chunk_size: u64,
) -> impl Stream<Item = Result<Bytes, StorageError>> + Send {
    let chunk = chunk_size.max(64 * 1024);
    futures::stream::try_unfold((start, end), move |(pos, end)| {
        let provider = provider.clone();
        let file_id = file_id.clone();
        async move {
            if let Some(end) = end {
                if pos >= end {
                    return Ok(None);
                }
            }
            let remaining = end.map(|e| e.saturating_sub(pos)).unwrap_or(u64::MAX);
            let want = remaining.min(chunk);
            if want == 0 {
                return Ok(None);
            }
            match provider.read_range(&file_id, pos, want).await {
                Ok(bytes) => {
                    if bytes.is_empty() {
                        return Ok(None);
                    }
                    let len = bytes.len() as u64;
                    Ok(Some((bytes, (pos + len, end))))
                }
                // 部分云盘在越过 EOF 时返回 416，视为正常结束。
                Err(StorageError::Api { status: 416, .. }) => Ok(None),
                Err(err) => Err(err),
            }
        }
    })
}

/// 带进度统计的 AsyncRead 包装器。
pub struct CountingReader<R> {
    inner: R,
    counter: Arc<AtomicU64>,
    total: Option<Arc<AtomicU64>>,
    read: u64,
    limit: Option<u64>,
}

impl<R> CountingReader<R> {
    pub fn new(inner: R, counter: Arc<AtomicU64>) -> Self {
        Self {
            inner,
            counter,
            total: None,
            read: 0,
            limit: None,
        }
    }

    /// 同时更新“总量”计数（用于计算进度百分比）。
    pub fn with_total(mut self, total: Arc<AtomicU64>) -> Self {
        self.total = Some(total);
        self
    }

    pub fn with_limit(mut self, limit: u64) -> Self {
        self.limit = Some(limit);
        self
    }

    pub fn bytes_read(&self) -> u64 {
        self.read
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for CountingReader<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let max_fill = match self.limit {
            Some(limit) => {
                let remaining = limit.saturating_sub(self.read);
                if remaining == 0 {
                    return Poll::Ready(Ok(()));
                }
                (remaining.min(buf.remaining() as u64)) as usize
            }
            None => buf.remaining(),
        };
        if max_fill == 0 {
            return Poll::Ready(Ok(()));
        }
        let n = {
            let unfilled = buf.initialize_unfilled();
            let mut limited = ReadBuf::new(&mut unfilled[..max_fill]);
            match Pin::new(&mut self.inner).poll_read(cx, &mut limited) {
                Poll::Ready(Ok(())) => limited.filled().len(),
                Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                Poll::Pending => return Poll::Pending,
            }
        };
        if n == 0 {
            return Poll::Ready(Ok(()));
        }
        buf.advance(n);
        self.read += n as u64;
        self.counter.fetch_add(n as u64, Ordering::Relaxed);
        if let Some(total) = &self.total {
            total.fetch_add(n as u64, Ordering::Relaxed);
        }
        Poll::Ready(Ok(()))
    }
}

/// 用 `tokio_util::io::ReaderStream` 把 AsyncRead 转成 Stream，附带错误类型转换。
pub fn reader_stream<R>(reader: R) -> impl Stream<Item = Result<Bytes, std::io::Error>>
where
    R: AsyncRead + Send + 'static,
{
    tokio_util::io::ReaderStream::new(reader)
}

/// 读取完整文件（受 `limit` 保护，避免误读超大文件）。
pub async fn read_limited<R: AsyncRead + Unpin>(
    reader: &mut R,
    limit: u64,
) -> std::io::Result<Bytes> {
    use tokio::io::AsyncReadExt;
    let mut out = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut remaining = limit;
    while remaining > 0 {
        let want = buf.len().min(remaining as usize);
        let n = reader.read(&mut buf[..want]).await?;
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
        remaining -= n as u64;
    }
    Ok(Bytes::from(out))
}

/// 组装多个内存分片（保持顺序），用于分片读取后的拼接。
pub fn concat_chunks(chunks: Vec<Bytes>, expected: usize) -> Bytes {
    if chunks.len() == 1 {
        return chunks.into_iter().next().unwrap_or_default();
    }
    let mut out = Vec::with_capacity(expected);
    for chunk in chunks {
        out.extend_from_slice(&chunk);
    }
    Bytes::from(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    async fn counting_reader_reports_bytes() {
        let data = Bytes::from_static(b"hello world");
        let mut reader =
            CountingReader::new(std::io::Cursor::new(data), Arc::new(AtomicU64::new(0)));
        let mut out = Vec::new();
        reader.read_to_end(&mut out).await.unwrap();
        assert_eq!(out, b"hello world");
        assert_eq!(reader.bytes_read(), 11);
    }

    #[tokio::test]
    async fn counting_reader_honours_limit() {
        let data = Bytes::from_static(b"0123456789");
        let mut reader =
            CountingReader::new(std::io::Cursor::new(data), Arc::new(AtomicU64::new(0)))
                .with_limit(4);
        let mut out = String::new();
        reader.read_to_string(&mut out).await.unwrap();
        assert_eq!(out, "0123");
    }
}
