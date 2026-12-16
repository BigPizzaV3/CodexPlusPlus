use super::*;
use tokio::io::{AsyncWrite, AsyncWriteExt};

pub(super) fn message(record: &Value) -> Value {
    json!({"id":record["id"],"author":{"role":"tool","name":"image_gen","metadata":{}},
        "create_time":record["time"],"update_time":record["time"],"content":{"content_type":"multimodal_text","parts":record["parts"]},
        "status":"finished_successfully","end_turn":true,"weight":1.0,"recipient":"all",
        "metadata":{"parent_id":record["user"],"turn_exchange_id":record["turn"],"model_slug":record["model"],
            "finish_details":{"type":"stop"},"is_complete":true}})
}

pub(super) fn waiting(j: &Job, mid: &str, turn: &str) -> Value {
    json!({"conversation_id":j.conversation,"message":{"id":mid,"author":{"role":"tool","name":"image_gen","metadata":{}},
        "create_time":now(),"content":{"content_type":"text","parts":[""]},"status":"in_progress","end_turn":false,
        "weight":1.0,"recipient":"all","metadata":{"parent_id":j.message,"turn_exchange_id":turn,
            "image_gen_async":true,"image_gen_task_id":mid}}})
}

pub(super) async fn open<S: AsyncWrite + Unpin>(s: &mut S) -> Result<()> {
    s.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n").await?;
    s.flush().await?;
    Ok(())
}
pub(super) async fn event<S: AsyncWrite + Unpin>(s: &mut S, v: Value) -> Result<()> {
    s.write_all(format!("data: {v}\n\n").as_bytes()).await?;
    s.flush().await?;
    Ok(())
}
pub(super) async fn end<S: AsyncWrite + Unpin>(s: &mut S, cid: &str, turn: &str) -> Result<()> {
    event(
        s,
        json!({"type":"main_stream_complete","conversation_id":cid,"turn_exchange_id":turn}),
    )
    .await?;
    event(
        s,
        json!({"type":"message_stream_complete","conversation_id":cid}),
    )
    .await?;
    s.write_all(b"data: [DONE]\n\n").await?;
    s.flush().await?;
    Ok(())
}
pub(super) async fn success<S: AsyncWrite + Unpin>(s: &mut S, r: &Value) -> Result<()> {
    event(s, json!({"conversation_id":r["cid"],"message":message(r)})).await?;
    end(
        s,
        r["cid"].as_str().context("conversation")?,
        r["turn"].as_str().context("turn")?,
    )
    .await
}
pub(super) async fn failed<S: AsyncWrite + Unpin>(
    s: &mut S,
    cid: &str,
    mid: &str,
    turn: &str,
    parent: &str,
    text: &str,
) -> Result<()> {
    event(
        s,
        json!({"type":"toast","level":"danger","message":text,"toast_id":mid}),
    )
    .await?;
    event(s,json!({"conversation_id":cid,"message":{"id":mid,"author":{"role":"assistant","metadata":{}},
        "status":"finished_successfully","end_turn":true,"create_time":now(),"recipient":"all","weight":1.0,
        "content":{"content_type":"text","parts":[text]},"metadata":{"parent_id":parent,"turn_exchange_id":turn,"is_complete":true}}})).await?;
    end(s, cid, turn).await
}
