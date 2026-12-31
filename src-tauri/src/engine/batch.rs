//! Fail-fast batch execution engine for `desktop_batch`.
//!
//! Executes a bounded sequence of desktop actions against a [`BatchExecutor`]
//! while guarding against foreground window drift, failed preconditions, and
//! cascading errors after the first failing step.

use std::time::Instant;

use serde::{Deserialize, Serialize};

/// Maximum number of steps permitted in a single batch.
pub const MAX_BATCH_STEPS: usize = 25;

/// Preconditions checked immediately before running a [`BatchStep`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct BatchExpect {
    /// Expected foreground window handle (HWND).
    #[serde(default)]
    pub window_hwnd: Option<u64>,
    /// Case-sensitive substring that must appear in the foreground window title.
    #[serde(default)]
    pub window_title_contains: Option<String>,
    /// Expected target element name.
    #[serde(default)]
    pub element_name: Option<String>,
    /// Expected target element UIA control type.
    #[serde(default)]
    pub control_type: Option<String>,
}

/// A single desktop action within a batch.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct BatchStep {
    /// Action verb: `"invoke"`, `"set_value"`, `"click"`, `"text"`, `"key"`, or `"sleep_ms"`.
    pub action: String,
    /// Optional UIA element identifier.
    #[serde(default)]
    pub target_id: Option<u32>,
    /// Optional action payload (text, key chord, value, or sleep duration string).
    #[serde(default)]
    pub value: Option<String>,
    /// Optional screen X coordinate (used by `"click"`).
    #[serde(default)]
    pub x: Option<f64>,
    /// Optional screen Y coordinate (used by `"click"`).
    #[serde(default)]
    pub y: Option<f64>,
    /// Optional precondition verified before this step runs.
    #[serde(default)]
    pub expect: Option<BatchExpect>,
}

/// Execution outcome for a single step in a batch.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct BatchStepReport {
    /// Zero-based index of the step in the submitted batch.
    pub index: usize,
    /// Action verb copied from the corresponding [`BatchStep`].
    pub action: String,
    /// One of `"ok"`, `"failed"`, or `"skipped"`.
    pub status: String,
    /// Wall-clock duration of this step in milliseconds (`0` for skipped steps).
    pub duration_ms: u64,
    /// Error message when `status == "failed"`.
    pub error: Option<String>,
}

/// Aggregate result returned by [`execute_batch`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct BatchReport {
    /// Total number of steps submitted in the batch.
    pub total: usize,
    /// Number of steps that completed with status `"ok"`.
    pub succeeded: usize,
    /// Index of the step that failed, if failure occurred at a specific step.
    pub failed_at: Option<usize>,
    /// `true` if the batch was rejected or aborted before completing all steps.
    pub aborted: bool,
    /// Human-readable reason when `aborted` is `true`.
    pub reason: Option<String>,
    /// Per-step execution reports (empty when the batch is rejected upfront).
    pub steps: Vec<BatchStepReport>,
}

/// Abstraction over live desktop inspection and action execution.
///
/// Keeping this as a trait lets the batch engine be unit-tested without
/// touching the real mouse, keyboard, or foreground window.
pub trait BatchExecutor {
    /// Returns `(hwnd, title)` for the current foreground window.
    fn current_window(&mut self) -> (u64, String);
    /// Verifies that `expect` holds against the current UI state.
    fn check_expect(&mut self, expect: &BatchExpect) -> Result<(), String>;
    /// Executes a single [`BatchStep`].
    fn run_step(&mut self, step: &BatchStep) -> Result<(), String>;
}

/// Executes `steps` sequentially with strict fail-fast semantics.
///
/// Rules:
/// - Empty batches and batches longer than [`MAX_BATCH_STEPS`] are rejected upfront.
/// - Before each step, unless `allow_window_change` is `true`, the foreground
///   window handle returned by `exec.current_window()` must equal `initial_hwnd`.
/// - If `step.expect` is `Some`, `exec.check_expect` must succeed before `run_step`.
/// - On the first failure (window drift, expectation mismatch, or `run_step` error),
///   the failing step is recorded as `"failed"` and all remaining steps are marked
///   `"skipped"`.
pub fn execute_batch(
    steps: &[BatchStep],
    initial_hwnd: u64,
    allow_window_change: bool,
    exec: &mut dyn BatchExecutor,
) -> BatchReport {
    if steps.is_empty() {
        return BatchReport {
            total: 0,
            succeeded: 0,
            failed_at: None,
            aborted: true,
            reason: Some("batch is empty".to_string()),
            steps: Vec::new(),
        };
    }

    if steps.len() > MAX_BATCH_STEPS {
        return BatchReport {
            total: steps.len(),
            succeeded: 0,
            failed_at: None,
            aborted: true,
            reason: Some(format!(
                "batch exceeds maximum of {MAX_BATCH_STEPS} steps (got {})",
                steps.len()
            )),
            steps: Vec::new(),
        };
    }

    let mut reports = Vec::with_capacity(steps.len());
    let mut succeeded = 0;

    for (index, step) in steps.iter().enumerate() {
        let start = Instant::now();

        let step_result = (|| -> Result<(), String> {
            if !allow_window_change {
                let (hwnd, title) = exec.current_window();
                if hwnd != initial_hwnd {
                    return Err(format!(
                        "foreground window changed before step {index}: expected hwnd {initial_hwnd}, got {hwnd} ({title:?})"
                    ));
                }
            }

            if let Some(expect) = &step.expect {
                exec.check_expect(expect)
                    .map_err(|err| format!("expectation failed at step {index}: {err}"))?;
            }

            exec.run_step(step)
                .map_err(|err| format!("step {index} ({}) failed: {err}", step.action))
        })();

        let duration_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);

        match step_result {
            Ok(()) => {
                succeeded += 1;
                reports.push(BatchStepReport {
                    index,
                    action: step.action.clone(),
                    status: "ok".to_string(),
                    duration_ms,
                    error: None,
                });
            }
            Err(reason) => {
                reports.push(BatchStepReport {
                    index,
                    action: step.action.clone(),
                    status: "failed".to_string(),
                    duration_ms,
                    error: Some(reason.clone()),
                });

                for (skipped_index, skipped_step) in steps.iter().enumerate().skip(index + 1) {
                    reports.push(BatchStepReport {
                        index: skipped_index,
                        action: skipped_step.action.clone(),
                        status: "skipped".to_string(),
                        duration_ms: 0,
                        error: None,
                    });
                }

                return BatchReport {
                    total: steps.len(),
                    succeeded,
                    failed_at: Some(index),
                    aborted: true,
                    reason: Some(reason),
                    steps: reports,
                };
            }
        }
    }

    BatchReport {
        total: steps.len(),
        succeeded,
        failed_at: None,
        aborted: false,
        reason: None,
        steps: reports,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockExecutor {
        windows: Vec<(u64, String)>,
        default_window: (u64, String),
        window_calls: usize,
        expect_results: Vec<Result<(), String>>,
        expect_calls: usize,
        step_results: Vec<Result<(), String>>,
        executed_actions: Vec<String>,
    }

    impl MockExecutor {
        fn new(hwnd: u64, title: &str) -> Self {
            Self {
                windows: Vec::new(),
                default_window: (hwnd, title.to_string()),
                window_calls: 0,
                expect_results: Vec::new(),
                expect_calls: 0,
                step_results: Vec::new(),
                executed_actions: Vec::new(),
            }
        }
    }

    impl BatchExecutor for MockExecutor {
        fn current_window(&mut self) -> (u64, String) {
            let idx = self.window_calls;
            self.window_calls += 1;
            self.windows
                .get(idx)
                .cloned()
                .unwrap_or_else(|| self.default_window.clone())
        }

        fn check_expect(&mut self, _expect: &BatchExpect) -> Result<(), String> {
            let idx = self.expect_calls;
            self.expect_calls += 1;
            self.expect_results
                .get(idx)
                .cloned()
                .unwrap_or(Ok(()))
        }

        fn run_step(&mut self, step: &BatchStep) -> Result<(), String> {
            let idx = self.executed_actions.len();
            self.executed_actions.push(step.action.clone());
            self.step_results.get(idx).cloned().unwrap_or(Ok(()))
        }
    }

    fn simple_step(action: &str) -> BatchStep {
        BatchStep {
            action: action.to_string(),
            target_id: None,
            value: None,
            x: None,
            y: None,
            expect: None,
        }
    }

    #[test]
    fn happy_path_runs_all_steps() {
        let mut exec = MockExecutor::new(100, "Editor");
        let mut step_with_expect = simple_step("set_value");
        step_with_expect.target_id = Some(42);
        step_with_expect.value = Some("hello".to_string());
        step_with_expect.expect = Some(BatchExpect {
            window_hwnd: Some(100),
            window_title_contains: Some("Editor".to_string()),
            element_name: Some("Input".to_string()),
            control_type: Some("Edit".to_string()),
        });

        let steps = vec![simple_step("click"), step_with_expect, simple_step("invoke")];
        let report = execute_batch(&steps, 100, false, &mut exec);

        assert!(!report.aborted);
        assert_eq!(report.total, 3);
        assert_eq!(report.succeeded, 3);
        assert_eq!(report.failed_at, None);
        assert_eq!(report.reason, None);
        assert_eq!(report.steps.len(), 3);
        assert!(report.steps.iter().all(|s| s.status == "ok" && s.error.is_none()));
        assert_eq!(exec.executed_actions, vec!["click", "set_value", "invoke"]);
        assert_eq!(exec.expect_calls, 1);
    }

    #[test]
    fn rejects_empty_batch() {
        let mut exec = MockExecutor::new(100, "Editor");
        let report = execute_batch(&[], 100, false, &mut exec);

        assert!(report.aborted);
        assert_eq!(report.total, 0);
        assert_eq!(report.succeeded, 0);
        assert_eq!(report.failed_at, None);
        assert_eq!(report.reason.as_deref(), Some("batch is empty"));
        assert!(report.steps.is_empty());
        assert_eq!(exec.window_calls, 0);
    }

    #[test]
    fn rejects_batch_exceeding_max_steps() {
        let mut exec = MockExecutor::new(100, "Editor");
        let steps: Vec<BatchStep> = (0..=MAX_BATCH_STEPS)
            .map(|_| simple_step("invoke"))
            .collect();
        let report = execute_batch(&steps, 100, false, &mut exec);

        assert!(report.aborted);
        assert_eq!(report.total, MAX_BATCH_STEPS + 1);
        assert_eq!(report.succeeded, 0);
        assert_eq!(report.failed_at, None);
        assert!(
            report
                .reason
                .as_deref()
                .is_some_and(|r| r.contains("exceeds maximum"))
        );
        assert!(report.steps.is_empty());
        assert_eq!(exec.window_calls, 0);
    }

    #[test]
    fn aborts_on_foreground_window_drift() {
        let mut exec = MockExecutor::new(100, "Editor");
        exec.windows = vec![(100, "Editor".to_string()), (999, "Popup".to_string())];
        let steps = vec![
            simple_step("click"),
            simple_step("text"),
            simple_step("key"),
        ];

        let report = execute_batch(&steps, 100, false, &mut exec);

        assert!(report.aborted);
        assert_eq!(report.total, 3);
        assert_eq!(report.succeeded, 1);
        assert_eq!(report.failed_at, Some(1));
        assert!(
            report
                .reason
                .as_deref()
                .is_some_and(|r| r.contains("foreground window changed") && r.contains("999"))
        );
        assert_eq!(report.steps[0].status, "ok");
        assert_eq!(report.steps[1].status, "failed");
        assert_eq!(report.steps[2].status, "skipped");
        assert_eq!(report.steps[2].duration_ms, 0);
        assert_eq!(exec.executed_actions, vec!["click"]);
    }

    #[test]
    fn allow_window_change_skips_hwnd_guard() {
        let mut exec = MockExecutor::new(999, "Popup");
        let steps = vec![simple_step("click"), simple_step("invoke")];

        let report = execute_batch(&steps, 100, true, &mut exec);

        assert!(!report.aborted);
        assert_eq!(report.succeeded, 2);
        assert_eq!(exec.window_calls, 0);
    }

    #[test]
    fn aborts_on_expect_mismatch() {
        let mut exec = MockExecutor::new(100, "Editor");
        exec.expect_results = vec![Err("element_name mismatch".to_string())];

        let mut guarded = simple_step("invoke");
        guarded.expect = Some(BatchExpect {
            element_name: Some("Save".to_string()),
            ..BatchExpect::default()
        });
        let steps = vec![simple_step("click"), guarded, simple_step("sleep_ms")];

        let report = execute_batch(&steps, 100, false, &mut exec);

        assert!(report.aborted);
        assert_eq!(report.succeeded, 1);
        assert_eq!(report.failed_at, Some(1));
        assert!(
            report
                .reason
                .as_deref()
                .is_some_and(|r| r.contains("expectation failed") && r.contains("element_name mismatch"))
        );
        assert_eq!(report.steps[0].status, "ok");
        assert_eq!(report.steps[1].status, "failed");
        assert_eq!(report.steps[2].status, "skipped");
        assert_eq!(exec.executed_actions, vec!["click"]);
    }

    #[test]
    fn aborts_mid_batch_on_action_error_and_skips_remaining() {
        let mut exec = MockExecutor::new(100, "Editor");
        exec.step_results = vec![Ok(()), Err("target not invokable".to_string()), Ok(())];
        let steps = vec![
            simple_step("click"),
            simple_step("invoke"),
            simple_step("text"),
            simple_step("key"),
        ];

        let report = execute_batch(&steps, 100, false, &mut exec);

        assert!(report.aborted);
        assert_eq!(report.total, 4);
        assert_eq!(report.succeeded, 1);
        assert_eq!(report.failed_at, Some(1));
        assert!(
            report
                .reason
                .as_deref()
                .is_some_and(|r| r.contains("target not invokable"))
        );
        assert_eq!(report.steps.len(), 4);
        assert_eq!(report.steps[0].status, "ok");
        assert_eq!(report.steps[1].status, "failed");
        assert_eq!(report.steps[2].status, "skipped");
        assert_eq!(report.steps[3].status, "skipped");
        assert_eq!(exec.executed_actions, vec!["click", "invoke"]);
    }
}
