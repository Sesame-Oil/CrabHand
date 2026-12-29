//! One outstanding group per interactive turn. Only a matching explicit reply can
//! unblock the tool; ordinary messages continue through the steering channel.
use crate::config::Provider;
use anyhow::{Result, bail, ensure};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, oneshot};

pub const NAME: &str = "request_user_input";

pub(crate) fn advertise(provider: Provider, body: &mut Value) {
    let Some(tools) = body["tools"].as_array_mut() else {
        return;
    };
    if tools.is_empty() || provider == Provider::Copilot {
        return;
    }
    let schema = json!({"type":"object","additionalProperties":false,"properties":{
        "questions":{"type":"array","maxItems":3,"items":{"type":"object","additionalProperties":false,
            "properties":{"question":{"type":"string"},"options":{"type":"array","maxItems":6,
                "items":{"type":"string"}}},"required":["question","options"]}},
        "wait":{"type":"boolean"},"request_id":{"type":"string"}},"required":["wait"]});
    let mut tool = json!({"name":NAME,"description":concat!(
        "Ask only when a user decision materially affects the work and cannot be inferred. ",
        "Ask 1-3 questions with up to 6 short options each. Use wait=false to continue independent work, ",
        "wait=true when blocked. To wait for an existing request, send its request_id and wait=true.")});
    if provider == Provider::Anthropic {
        tool["input_schema"] = schema;
    } else {
        tool["parameters"] = schema;
        if provider == Provider::OpenaiChat {
            tool = json!({"type":"function","function":tool});
        } else {
            tool["type"] = json!("function");
            tool["strict"] = json!(false);
        }
    }
    tools.push(tool);
}

struct Pending {
    group: Value,
    waiter: Option<oneshot::Sender<String>>,
}

#[derive(Clone, Default)]
pub struct Questions(Arc<Mutex<Option<Pending>>>);

impl Questions {
    pub fn pending(&self) -> Option<Value> {
        self.0.lock().unwrap().as_ref().map(|p| p.group.clone())
    }

    pub fn answer(
        &self,
        id: &str,
        answers: Option<Vec<String>>,
        steer: &mpsc::Sender<String>,
    ) -> Result<String> {
        let mut guard = self.0.lock().unwrap();
        let Some(current) = guard.as_mut().filter(|p| p.group["request_id"] == id) else {
            bail!("question is no longer pending");
        };
        let questions = current.group["questions"].as_array().unwrap();
        let message = match answers {
            Some(answers) => {
                ensure!(
                    answers.len() == questions.len()
                        && answers
                            .iter()
                            .all(|s| !s.trim().is_empty() && s.len() <= 4096),
                    "answer every question or skip this group"
                );
                let pairs: Vec<_> = questions
                    .iter()
                    .zip(answers)
                    .map(|(q, a)| json!({"question":q["question"],"answer":a}))
                    .collect();
                json!({"request_id":id,"answers":pairs})
            }
            None => json!({"request_id":id,"skipped":true}),
        }
        .to_string();
        if let Some(tx) = current.waiter.take() {
            ensure!(tx.send(message.clone()).is_ok(), "question expired");
        } else {
            ensure!(
                steer.try_send(message.clone()).is_ok(),
                "turn finished or queue full"
            );
        }
        *guard = None;
        Ok(message)
    }

    pub(crate) async fn ask(&self, args: &Value, event: &mut impl FnMut(Value)) -> String {
        let wait = args["wait"].as_bool().unwrap_or(false);
        let (tx, rx) = oneshot::channel();
        let group = {
            let mut guard = self.0.lock().unwrap();
            if let Some(current) = guard.as_mut() {
                if !wait || args["request_id"] != current.group["request_id"] {
                    return json!({"pending":current.group}).to_string();
                }
                current.waiter = Some(tx);
                current.group["wait"] = json!(true);
                current.group.clone()
            } else {
                if args["request_id"].as_str().is_some_and(|id| !id.is_empty()) {
                    return "No such pending request; check the conversation for an answer.".into();
                }
                let valid = args["questions"].as_array().is_some_and(|qs| {
                    (1..=3).contains(&qs.len())
                        && qs.iter().all(|q| {
                            q["question"]
                                .as_str()
                                .is_some_and(|s| !s.trim().is_empty() && s.len() <= 1024)
                                && q["options"].as_array().is_some_and(|options| {
                                    options.len() <= 6
                                        && options.iter().all(|o| {
                                            o.as_str().is_some_and(|s| {
                                                !s.trim().is_empty() && s.len() <= 256
                                            })
                                        })
                                })
                        })
                });
                if !valid {
                    return "Expected 1-3 questions with a question string and an array of up to 6 options.".into();
                }
                let group = json!({"request_id":uuid::Uuid::new_v4().to_string(),
                    "questions":args["questions"],"wait":wait});
                *guard = Some(Pending {
                    group: group.clone(),
                    waiter: wait.then_some(tx),
                });
                group
            }
        };
        event(json!({"type":"question","group":group}));
        if wait {
            rx.await.unwrap_or_else(|_| "Question expired".into())
        } else {
            json!({"pending":true,"request_id":group["request_id"]}).to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn question_schemas_use_the_native_provider_format() {
        for provider in [
            Provider::OpenaiResponses,
            Provider::OpenaiChat,
            Provider::Anthropic,
            Provider::Copilot,
        ] {
            let mut body = json!({"tools":[{"name":"bash"}]});
            advertise(provider, &mut body);
            match provider {
                Provider::OpenaiResponses => assert_eq!(body["tools"][1]["name"], NAME),
                Provider::OpenaiChat => assert_eq!(body["tools"][1]["function"]["name"], NAME),
                Provider::Anthropic => assert!(body["tools"][1]["input_schema"].is_object()),
                Provider::Copilot => assert_eq!(body["tools"].as_array().unwrap().len(), 1),
            }
        }
    }

    #[tokio::test]
    async fn only_explicit_answers_release_a_waiter() {
        let questions = Questions::default();
        let args = json!({"questions":[{"question":"Which?","options":["A","B"]}],"wait":false});
        let (tx, mut rx) = mpsc::channel(4);
        questions.ask(&args, &mut |_| {}).await;
        let id = questions.pending().unwrap()["request_id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(questions.answer("other", None, &tx).is_err());
        let answer = questions
            .ask(&json!({"request_id":id,"wait":true}), &mut |_| {
                assert!(questions.answer(&id, Some(vec![]), &tx).is_err());
                questions
                    .answer(&id, Some(vec!["직접 입력".into()]), &tx)
                    .unwrap();
            })
            .await;
        assert!(answer.contains("직접 입력"));
        assert!(rx.try_recv().is_err());
        assert!(questions.pending().is_none());
        questions.ask(&args, &mut |_| {}).await;
        let pending = questions.pending().unwrap();
        questions
            .answer(pending["request_id"].as_str().unwrap(), None, &tx)
            .unwrap();
        assert!(rx.recv().await.unwrap().contains("skipped"));
    }
}
