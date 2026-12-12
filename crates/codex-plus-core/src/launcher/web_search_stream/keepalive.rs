use std::future::Future;
use std::pin::Pin;

use tokio::io::AsyncWriteExt;

pub(crate) async fn wait_with_web_search_keepalive<T>(
    stream: &mut tokio::net::TcpStream,
    future: Pin<Box<dyn Future<Output = T> + Send + '_>>,
) -> anyhow::Result<T> {
    wait_with_web_search_keepalive_at_interval(stream, future, super::WEB_SEARCH_KEEPALIVE_INTERVAL)
        .await
}

async fn wait_with_web_search_keepalive_at_interval<T>(
    stream: &mut tokio::net::TcpStream,
    future: Pin<Box<dyn Future<Output = T> + Send + '_>>,
    interval: std::time::Duration,
) -> anyhow::Result<T> {
    let mut future = future;
    let sleep = tokio::time::sleep(interval);
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            result = &mut future => return Ok(result),
            _ = &mut sleep => {
                stream.write_all(super::WEB_SEARCH_KEEPALIVE).await?;
                sleep
                    .as_mut()
                    .reset(tokio::time::Instant::now() + interval);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn web_search_wait_writes_keepalive_comments_while_pending() {
        let downstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut reader = tokio::net::TcpStream::connect(downstream.local_addr().unwrap())
            .await
            .unwrap();
        let (mut writer, _) = downstream.accept().await.unwrap();
        let waited = tokio::spawn(async move {
            let value = super::wait_with_web_search_keepalive_at_interval(
                &mut writer,
                Box::pin(async {
                    tokio::time::sleep(std::time::Duration::from_millis(40)).await;
                    7
                }),
                std::time::Duration::from_millis(5),
            )
            .await
            .unwrap();
            assert_eq!(value, 7);
            writer.shutdown().await.unwrap();
        });

        let mut output = Vec::new();
        reader.read_to_end(&mut output).await.unwrap();
        waited.await.unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains(": codex-plus-web-search-keepalive\n\n"));
        assert!(
            output
                .matches(": codex-plus-web-search-keepalive\n\n")
                .count()
                >= 1
        );
    }
}
