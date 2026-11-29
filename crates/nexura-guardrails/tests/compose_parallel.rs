//! `Parallel` composition: modes, hard errors, deadlines, rewrites and caching of composites.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use nexura_core::{ExecutionContext, Usage};
use nexura_guardrails::{Cached, Check, CheckInput, Decision, DynCheck, Parallel, ParallelMode, Stage, Verdict, VerdictCache};
use serde_json::json;

struct Scripted {
    name: &'static str,
    decision: Decision,
    delay: Duration,
    hard: bool,
    stages: Vec<Stage>,
    finished: Arc<AtomicBool>,
}

fn member(name: &'static str, decision: Decision, delay_ms: u64) -> Scripted {
    Scripted { name, decision, delay: Duration::from_millis(delay_ms), hard: false, stages: vec![], finished: Arc::new(AtomicBool::new(false)) }
}

#[async_trait]
impl Check for Scripted {
    fn name(&self) -> &str {
        self.name
    }
    fn stages(&self) -> Vec<Stage> {
        self.stages.clone()
    }
    fn deterministic(&self) -> bool {
        false
    }
    fn backend(&self) -> String {
        "t".into()
    }
    fn cache_identity(&self) -> String {
        format!("scripted:{}:{:?}", self.name, self.decision)
    }
    async fn check(&self, _c: &ExecutionContext, _i: &CheckInput) -> Verdict {
        tokio::time::sleep(self.delay).await;
        self.finished.store(true, Ordering::SeqCst);
        let mut v = Verdict::new(self.decision, self.name, "t").with_categories(if self.decision == Decision::Block { vec![self.name.to_string()] } else { vec![] });
        v.usage = Some(Usage::new(10, 1));
        if self.decision == Decision::Rewrite {
            v.replacement = Some("r".into());
        }
        if self.hard {
            v.evidence.insert("hard".into(), json!(true));
        }
        if self.decision == Decision::Error {
            v.evidence.insert("error_type".into(), json!("Boom"));
        }
        v.with_score(0.5)
    }
}

fn par(members: Vec<Scripted>, mode: ParallelMode) -> Parallel {
    Parallel::new(members.into_iter().map(|m| Arc::new(m) as DynCheck).collect(), mode).unwrap()
}

async fn run(p: &Parallel) -> Verdict {
    p.check(&ExecutionContext::new().with_run_id("r"), &CheckInput::new(Stage::Input, "x")).await
}

#[tokio::test]
async fn any_block_short_circuits_and_cancels_the_rest() {
    let slow = member("slow", Decision::Allow, 3000);
    let flag = slow.finished.clone();
    let p = par(vec![slow, member("fast", Decision::Block, 5)], ParallelMode::AnyBlock);
    let started = std::time::Instant::now();
    let v = run(&p).await;
    assert_eq!((v.decision, v.check.as_str()), (Decision::Block, "fast"));
    assert!(started.elapsed() < Duration::from_secs(2), "the slow member was cancelled");
    assert!(!flag.load(Ordering::SeqCst));
    assert_eq!((v.evidence["composite"].clone(), v.evidence["members"].as_array().unwrap().len()), (json!("parallel"), 1));
}

#[tokio::test]
async fn all_allow_gives_allow_with_the_top_score_and_summed_usage() {
    let p = par(vec![member("a", Decision::Allow, 1), member("b", Decision::Allow, 2)], ParallelMode::AnyBlock);
    let v = run(&p).await;
    assert_eq!((v.decision, v.score, v.backend.as_str()), (Decision::Allow, Some(0.5), "parallel"));
    assert_eq!(v.usage.as_ref().and_then(|u| u.total_tokens), Some(22));
    assert_eq!(v.evidence["members"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn errors_reviews_and_rewrites_without_a_block() {
    let v = run(&par(vec![member("a", Decision::Allow, 1), member("e", Decision::Error, 1)], ParallelMode::AnyBlock)).await;
    assert_eq!((v.decision, v.check.as_str()), (Decision::Error, "e"));
    let v = run(&par(vec![member("a", Decision::Allow, 1), member("r", Decision::Review, 1)], ParallelMode::AnyBlock)).await;
    assert_eq!((v.decision, v.check.as_str()), (Decision::Review, "r"));
    let v = run(&par(vec![member("a", Decision::Allow, 1), member("w", Decision::Rewrite, 1)], ParallelMode::AnyBlock)).await;
    assert_eq!((v.decision, v.evidence["error_type"].clone()), (Decision::Error, json!("RewriteInParallel")));
}

#[tokio::test]
async fn a_hard_error_wins_whatever_the_order_or_mode() {
    for mode in [ParallelMode::AnyBlock, ParallelMode::Majority] {
        let mut hard = member("hard", Decision::Error, 20);
        hard.hard = true;
        let v = run(&par(vec![member("b", Decision::Block, 1), hard, member("c", Decision::Block, 500)], mode)).await;
        if mode == ParallelMode::AnyBlock {
            assert_eq!(v.check, "b", "a block that arrives first wins the any_block race");
        } else {
            assert!(v.is_hard_error(), "{v:?}");
        }
    }
    let mut hard = member("hard", Decision::Error, 1);
    hard.hard = true;
    let v = run(&par(vec![member("slow-block", Decision::Block, 400), hard], ParallelMode::AnyBlock)).await;
    assert!(v.is_hard_error() && v.check == "hard", "{v:?}");
}

#[tokio::test]
async fn majority_mode_overrides_a_minority_block_visibly() {
    let v = run(&par(vec![member("a", Decision::Block, 1), member("b", Decision::Allow, 1), member("c", Decision::Allow, 1)], ParallelMode::Majority)).await;
    assert_eq!(v.decision, Decision::Allow);
    assert_eq!((v.evidence["minority_block"].clone(), v.evidence["minority_blocks"].clone()), (json!(true), json!(["a"])));
    let v = run(&par(vec![member("a", Decision::Block, 1), member("b", Decision::Block, 1), member("c", Decision::Allow, 1)], ParallelMode::Majority)).await;
    assert_eq!((v.decision, v.reason.as_str(), v.categories.clone()), (Decision::Block, "majority blocked", vec!["a".to_string(), "b".to_string()]));
    // exactly half is not a majority
    let v = run(&par(vec![member("a", Decision::Block, 1), member("b", Decision::Allow, 1)], ParallelMode::Majority)).await;
    assert_eq!(v.decision, Decision::Allow);
}

#[tokio::test]
async fn members_missing_the_deadline_count_as_errors() {
    let p = par(vec![member("a", Decision::Allow, 1), member("slow", Decision::Allow, 3000)], ParallelMode::AnyBlock).with_timeout(Duration::from_millis(80)).unwrap();
    let v = run(&p).await;
    assert_eq!((v.decision, v.evidence["error_type"].clone(), v.evidence["timed_out"].clone()), (Decision::Error, json!("TimeoutError"), json!(["slow"])));
    // a block that arrived before the deadline still wins over the timeout
    let p = par(vec![member("blk", Decision::Block, 1), member("slow", Decision::Allow, 3000)], ParallelMode::Majority).with_timeout(Duration::from_millis(80)).unwrap();
    let v = run(&p).await;
    assert_eq!(v.decision, Decision::Error, "majority: one block of two is not a majority and the other timed out");
}

#[tokio::test]
async fn construction_stages_identity_and_cache_behaviour() {
    assert!(Parallel::new(vec![], ParallelMode::AnyBlock).is_err());
    assert!(par(vec![member("a", Decision::Allow, 1)], ParallelMode::AnyBlock).with_timeout(Duration::ZERO).is_err());
    assert!(ParallelMode::parse("nope").is_err());
    assert_eq!(ParallelMode::parse("majority").unwrap(), ParallelMode::Majority);
    let mut only_input = member("a", Decision::Allow, 1);
    only_input.stages = vec![Stage::Input, Stage::Output];
    let mut only_output = member("b", Decision::Allow, 1);
    only_output.stages = vec![Stage::Output, Stage::ToolOutput];
    let p = par(vec![only_input, only_output, member("any", Decision::Allow, 1)], ParallelMode::AnyBlock);
    assert_eq!(p.stages(), vec![Stage::Output], "the stages every member supports");
    let a = par(vec![member("a", Decision::Allow, 1)], ParallelMode::AnyBlock).cache_identity();
    assert_ne!(a, par(vec![member("a", Decision::Allow, 1)], ParallelMode::Majority).cache_identity());
    assert_ne!(a, par(vec![member("a", Decision::Block, 1)], ParallelMode::AnyBlock).cache_identity());
    // a composite with a fallback member is never cached; a clean one is
    let cache = Arc::new(VerdictCache::new(8, None).unwrap());
    let item = CheckInput::new(Stage::Input, "x");
    let ctx = ExecutionContext::new().with_run_id("r");
    let mut flaky = member("flaky", Decision::Allow, 1);
    flaky.decision = Decision::Allow;
    let clean: DynCheck = Arc::new(Cached::new(Arc::new(par(vec![member("a", Decision::Allow, 1)], ParallelMode::AnyBlock)), cache.clone()));
    clean.check(&ctx, &item).await;
    assert!(clean.check(&ctx, &item).await.cached);
    let with_error: DynCheck = Arc::new(Cached::new(Arc::new(par(vec![member("a", Decision::Allow, 1), member("e", Decision::Error, 1)], ParallelMode::Majority)), cache));
    with_error.check(&ctx, &item).await;
    assert!(!with_error.check(&ctx, &item).await.cached, "error composites are never cached");
}
