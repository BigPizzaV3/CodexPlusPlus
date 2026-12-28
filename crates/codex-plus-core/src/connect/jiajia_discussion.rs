//! 微信讨论只读本条纯文字，不加载专注会话和附件，也不把发言写入桥接状态。
use super::{JiajiaBridge, WeixinClient};
use crate::agent_collaboration::discussion::{DiscussionTurn, available_models, speak};
use crate::connect::AbortOnDrop;

const USAGE: &str = "用法：/讨论 提案模型 | 审阅模型 | 裁判模型 | 议题\n将依次请求三个模型，后续模型会收到议题和前序回答。发 /停止讨论 可中止。";

fn parse_args(arg: &str) -> Option<([&str; 3], &str)> {
    let mut fields = arg.splitn(4, ['|', '｜']).map(str::trim);
    let models = [fields.next()?, fields.next()?, fields.next()?];
    let topic = fields.next()?;
    (models.iter().all(|m| !m.is_empty()) && !topic.is_empty() && topic.len() <= 16 * 1024)
        .then_some((models, topic))
}

impl JiajiaBridge {
    pub(super) fn discuss(&self, peer: &str, token: &str, arg: Option<String>) -> String {
        if !self.is_owner(peer) {
            return "多模型讨论只对扫码绑定的本人开放。".into();
        }
        let Some(arg) = arg else {
            return match self.inner().discussion.take() {
                Some(task) if !task.0.is_finished() => {
                    "已停止讨论，已发出的请求可能仍会计费。".into()
                }
                _ => "当前没有进行中的讨论。".into(),
            };
        };
        if !arg.is_empty() && parse_args(&arg).is_none() {
            return USAGE.into();
        }
        let Ok(available) = available_models() else {
            return "请先在管理器中为 Codex 接入本地服务并选择模型。".into();
        };
        let Some((models, topic)) = parse_args(&arg) else {
            return format!("{USAGE}\n可用模型：{}", available.join("、"));
        };
        if !models.iter().all(|id| available.iter().any(|m| m == id)) {
            return "有模型未接入 Codex，未发起讨论。发 /讨论 查看可用模型。".into();
        }
        let mut inner = self.inner();
        if inner
            .discussion
            .as_ref()
            .is_some_and(|task| !task.0.is_finished())
        {
            return "已有讨论进行中，可发 /停止讨论 后重试。".into();
        }
        let client = self.client.clone();
        let (peer, token) = (peer.to_owned(), token.to_owned());
        let (models, topic) = (models.map(str::to_owned), topic.to_owned());
        // 不阻塞微信收信和审批。连接退出时随桥接对象取消，避免继续发起后续请求。
        inner.discussion = Some(AbortOnDrop(tokio::spawn(async move {
            run_rounds(&client, &peer, &token, &models, &topic, speak).await;
        })));
        "已开始讨论，依次返回提案、审阅和裁判意见。可发 /停止讨论。".into()
    }
}

pub(super) async fn run_rounds<F, Fut>(
    client: &WeixinClient,
    peer: &str,
    token: &str,
    models: &[String; 3],
    topic: &str,
    mut respond: F,
) where
    F: FnMut(DiscussionTurn) -> Fut,
    Fut: Future<Output = anyhow::Result<String>>,
{
    let mut answers = Vec::new();
    for (role, model) in ["提案人", "审阅人", "裁判"].into_iter().zip(models) {
        let turn = DiscussionTurn::new(model, topic, &answers);
        let Ok(answer) = respond(turn).await else {
            let text = format!("{role}未能完成回答，讨论已停止。请检查本地服务和模型设置。");
            let _ = client.send_text_chunks(peer, &text, token).await;
            return;
        };
        let text = format!("{role} · {model}\n{answer}");
        if client.send_text_chunks(peer, &text, token).await.is_err() {
            return;
        }
        answers.push(answer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn require_three_explicit_models_and_preserve_the_topic() {
        assert_eq!(
            parse_args("A | B｜ C | 议题 | 选项"),
            Some((["A", "B", "C"], "议题 | 选项"))
        );
        for text in ["", "A|B|C", "A| |C|议题", "A|B|C| "] {
            assert_eq!(parse_args(text), None);
        }
    }
}
