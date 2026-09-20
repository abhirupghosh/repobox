//! Which hosted runtime owns a record, and what a caller may ask it.
//!
//! `stack.rs` used to construct a `ModalRuntime` unconditionally and then ask
//! it one of two questions: *do you hold records?* and *act on this record*.
//! Both are wrong once a second provider exists — the first would find only
//! Modal's records, and the second would drive Modal against a record some
//! other control plane created. Discovery therefore reads every provider's
//! directory ([`crate::record::list_records`]) and action is dispatched on the
//! record's own `provider` through the trait below.

use std::future::Future;
use std::pin::Pin;

use async_trait::async_trait;
use repobox_core::Result;
use repobox_core::stack_errors::StackErrorCode;

use crate::logs::HostedLogOutcome;
use crate::ready::Liveness;
use crate::record::HostedRecord;
use crate::sidecar::StreamSink;

/// Where a hosted log stream's already-redacted lines go.
///
/// The bound is spelled `for<'l>` rather than left to elision because this is
/// a trait-object parameter on an object-safe method: without it the two
/// `&str`s would be pinned to the call's own lifetime and no ordinary
/// `|stream, line|` closure would satisfy it.
pub type LogSink<'a> = &'a mut dyn for<'s, 'l> FnMut(&'s str, &'l str) -> Result<()>;

/// A remote command that started and completed.
pub struct HostedExec {
    /// `argv[0]` only. The rest of the vector is caller text that can carry
    /// anything, so it never reaches an event — ADR 0001 §10 specifies
    /// `hosted_exec` data as `{argv_head, returncode}`.
    pub argv_head: String,
    /// The remote wait status, already normalized to `0..=255` by the sidecar
    /// (a signal death is reported as `128+signal`, matching the local path).
    pub returncode: u8,
}

/// A hosted record cleared by `stack down --force` without proof the sandbox died.
pub struct UnreapedSandbox {
    pub launch_id: String,
    pub sandbox_id: Option<String>,
    pub sandbox_name: String,
    pub reason: String,
}

/// Outcome of one provider's teardown: what was proven gone, and what was only
/// forgotten.
///
/// The checkout lock is deliberately not in here. It is keyed on a fingerprint
/// of the *worktree* and lives under a provider-free directory, so it is
/// released once by the caller after every provider that held a record has been
/// torn down — never once per provider, which would let the second release
/// report `absent` for a lock the first had just cleared.
pub struct Termination {
    /// Launch ids whose record this teardown removed from disk.
    pub deleted: Vec<String>,
    /// Launch ids whose sandbox was **stopped** and whose record was kept.
    ///
    /// Separate from `deleted` because the two are opposite facts and a caller
    /// acts differently on each: a deleted record is gone and the next `stack
    /// up` creates a sandbox, while a stopped one is the handle that same
    /// launch resumes. Folding a stop into `deleted` would tell an agent its
    /// only handle to a retained, resumable sandbox had been thrown away;
    /// reporting neither — which Daytona did — made `stack down` claim no
    /// launch record remained to terminate while three had just been stopped.
    /// Modal never stops anything, so its list is always empty.
    pub stopped: Vec<String>,
    pub unreaped: Vec<UnreapedSandbox>,
}

/// The post-launch verbs `stack.rs` dispatches on an existing record.
///
/// Launch is deliberately absent: Modal bakes an image and Daytona syncs a
/// worktree into a snapshot, so their launch signatures do not converge and a
/// lowest-common-denominator `launch()` would force one of them to lie about
/// what it did. Everything below takes a record that already exists, or walks
/// the records this provider wrote.
///
/// `?Send`: the sidecar transport keeps its per-stream state in `Cell` and
/// `RefCell`, so a streaming verb's future is not `Send` and never has been.
/// It is driven on the caller's own task — `stack.rs` awaits it in place and
/// nothing spawns it — and demanding `Send` here would only force that state
/// into locks no second thread would ever contend for. The runtime *value*
/// stays `Send + Sync` so a registry can be shared.
#[async_trait(?Send)]
pub trait HostedRuntime: Send + Sync {
    /// The `provider` string this runtime writes into, and dispatches on, a
    /// record.
    fn provider(&self) -> &'static str;

    /// Every record this provider holds for one workspace and environment,
    /// newest launch first. This is the listing its own teardown walks, so a
    /// registry that asks it "are you present?" and a `stack down` that asks it
    /// "what did you clear?" can never disagree.
    fn records(&self) -> Result<Vec<HostedRecord>>;

    /// Tear down every record this provider holds. See [`Termination`] for why
    /// the checkout lock is not part of the answer.
    async fn terminate_records(&self, force: bool) -> Result<Termination>;

    /// The control-plane liveness poll under a read surface's short ceiling.
    async fn observe_sandbox_liveness_for_status(&self, record: &HostedRecord) -> Liveness;

    /// Stream one log source to `on_line`, already redacted by the provider.
    ///
    /// `interrupt` is boxed and `on_line` is a trait object because this trait
    /// is object-safe by design: `stack.rs` holds a `&dyn HostedRuntime` it
    /// resolved from a record, and a generic method could not be called
    /// through it.
    async fn stream_hosted_logs<'a>(
        &'a self,
        record: &'a HostedRecord,
        source: &'a str,
        tail: usize,
        follow: bool,
        interrupt: Pin<Box<dyn Future<Output = ()> + 'a>>,
        on_line: LogSink<'a>,
    ) -> Result<HostedLogOutcome>;

    /// Run `argv` inside the recorded sandbox and return its exit status.
    async fn exec<'a>(
        &'a self,
        record: &'a HostedRecord,
        sandbox_id: &'a str,
        argv: &'a [String],
        sink: StreamSink<'a>,
    ) -> Result<HostedExec>;
}

/// The hosted runtimes this build compiled in, keyed by their provider names.
///
/// A record naming a provider that is not in here is reported, never guessed
/// at: it is still a live, billing sandbox, and hiding it is the orphan class
/// ADR 0001 §9 exists to prevent.
pub struct HostedRuntimeRegistry {
    runtimes: Vec<Box<dyn HostedRuntime>>,
}

impl HostedRuntimeRegistry {
    pub fn new(runtimes: Vec<Box<dyn HostedRuntime>>) -> Self {
        Self { runtimes }
    }

    /// The runtime that owns `provider`, keyed on a record and never on argv.
    ///
    /// `stack status` in a checkout whose last launch was Modal must answer
    /// about that Modal sandbox even when the manifest now defaults to
    /// something else.
    pub fn resolve(&self, provider: &str) -> Result<&dyn HostedRuntime> {
        self.runtimes
            .iter()
            .map(Box::as_ref)
            .find(|runtime| runtime.provider() == provider)
            .ok_or_else(|| {
                StackErrorCode::HostedRuntimeUnknown.error(format!(
                    "hosted record names provider `{provider}`, which this repobox build cannot drive; the sandbox may still be running"
                ))
            })
    }

    /// Every runtime that holds at least one record for this workspace and
    /// environment, in registry order.
    ///
    /// `records` is the cross-provider listing, and every one of them has to
    /// name a driveable provider before a single teardown runs: a `stack down`
    /// that silently tore down the half it understood would report a clean
    /// environment while the other half kept billing.
    pub fn holding_records(&self, records: &[HostedRecord]) -> Result<Vec<&dyn HostedRuntime>> {
        for record in records {
            self.resolve(&record.provider)?;
        }
        let mut present = Vec::new();
        for runtime in &self.runtimes {
            if !runtime.records()?.is_empty() {
                present.push(runtime.as_ref());
            }
        }
        Ok(present)
    }
}

#[cfg(test)]
mod tests {
    use super::{HostedExec, HostedRuntime, HostedRuntimeRegistry, LogSink, Termination};
    use crate::logs::HostedLogOutcome;
    use crate::ready::Liveness;
    use crate::record::{HostedRecord, list_records, record_path, write_hosted_record};
    use crate::sidecar::StreamSink;
    use async_trait::async_trait;
    use repobox_core::Result;
    use repobox_core::paths::RepoboxPaths;
    use repobox_core::stack_errors::StackErrorCode;
    use std::future::Future;
    use std::pin::Pin;
    use uuid::Uuid;

    /// A runtime that claims a provider name and reads that provider's records.
    ///
    /// Selection is the only thing under test, so the streaming verbs are not
    /// implemented: reaching one would mean the registry had dispatched a
    /// record to a runtime this test never pointed at it.
    struct FakeHostedRuntime {
        provider: &'static str,
        paths: RepoboxPaths,
        workspace_id: Uuid,
        environment: String,
    }

    #[async_trait(?Send)]
    impl HostedRuntime for FakeHostedRuntime {
        fn provider(&self) -> &'static str {
            self.provider
        }

        fn records(&self) -> Result<Vec<HostedRecord>> {
            Ok(crate::record::list_hosted_records(
                &self.paths,
                self.provider,
                self.workspace_id,
                &self.environment,
            )?
            .into_iter()
            .map(|(_, _, record)| record)
            .collect())
        }

        async fn terminate_records(&self, _force: bool) -> Result<Termination> {
            Ok(Termination {
                deleted: self
                    .records()?
                    .into_iter()
                    .map(|record| record.sandbox_name)
                    .collect(),
                stopped: Vec::new(),
                unreaped: Vec::new(),
            })
        }

        async fn observe_sandbox_liveness_for_status(&self, _record: &HostedRecord) -> Liveness {
            Liveness::NotChecked
        }

        async fn stream_hosted_logs<'a>(
            &'a self,
            _record: &'a HostedRecord,
            _source: &'a str,
            _tail: usize,
            _follow: bool,
            _interrupt: Pin<Box<dyn Future<Output = ()> + 'a>>,
            _on_line: LogSink<'a>,
        ) -> Result<HostedLogOutcome> {
            unimplemented!("the selection seam never streams")
        }

        async fn exec<'a>(
            &'a self,
            _record: &'a HostedRecord,
            _sandbox_id: &'a str,
            _argv: &'a [String],
            _sink: StreamSink<'a>,
        ) -> Result<HostedExec> {
            unimplemented!("the selection seam never execs")
        }
    }

    fn paths(root: &std::path::Path) -> RepoboxPaths {
        RepoboxPaths {
            config_dir: root.join("config"),
            state_dir: root.join("state"),
            cache_dir: root.join("cache"),
        }
    }

    fn seed(paths: &RepoboxPaths, provider: &str, workspace_id: Uuid, environment: &str) -> String {
        let launch_id = Uuid::new_v4().to_string();
        let mut record = HostedRecord::reservation_for(
            provider,
            format!("rbx-{launch_id}"),
            workspace_id,
            environment,
        );
        record.sandbox_id = Some(format!("sb-{provider}"));
        write_hosted_record(
            &record_path(paths, provider, workspace_id, environment, &launch_id),
            &record,
        )
        .expect("seed record");
        record.sandbox_name
    }

    fn fake(
        provider: &'static str,
        paths: &RepoboxPaths,
        workspace_id: Uuid,
        environment: &str,
    ) -> Box<dyn HostedRuntime> {
        Box::new(FakeHostedRuntime {
            provider,
            paths: paths.clone(),
            workspace_id,
            environment: environment.to_owned(),
        })
    }

    /// Discovery reads every provider's directory, and one environment's
    /// records never leak into another's: a second runtime's live sandbox must
    /// be visible to the read surfaces, and only in the environment that
    /// launched it.
    #[test]
    fn records_are_listed_across_providers_and_scoped_per_environment() {
        let directory = tempfile::tempdir().unwrap();
        let paths = paths(directory.path());
        let workspace_id = Uuid::new_v4();
        seed(&paths, "modal", workspace_id, "feature/one");
        seed(&paths, "fakery", workspace_id, "feature/two");
        seed(&paths, "modal", workspace_id, "feature/two");

        let one = list_records(&paths, workspace_id, "feature/one").unwrap();
        assert_eq!(
            one.iter().map(|r| r.provider.as_str()).collect::<Vec<_>>(),
            ["modal"]
        );
        let mut two = list_records(&paths, workspace_id, "feature/two")
            .unwrap()
            .into_iter()
            .map(|record| record.provider)
            .collect::<Vec<_>>();
        two.sort();
        assert_eq!(two, ["fakery", "modal"]);
    }

    /// Two providers holding records for one environment is two live
    /// sandboxes, so a teardown has to reach both rather than pick one.
    #[test]
    fn every_provider_holding_a_record_is_present() {
        let directory = tempfile::tempdir().unwrap();
        let paths = paths(directory.path());
        let workspace_id = Uuid::new_v4();
        seed(&paths, "modal", workspace_id, "shared");
        seed(&paths, "fakery", workspace_id, "shared");
        let registry = HostedRuntimeRegistry::new(vec![
            fake("modal", &paths, workspace_id, "shared"),
            fake("fakery", &paths, workspace_id, "shared"),
        ]);

        let records = list_records(&paths, workspace_id, "shared").unwrap();
        let present = registry
            .holding_records(&records)
            .unwrap()
            .into_iter()
            .map(HostedRuntime::provider)
            .collect::<Vec<_>>();
        assert_eq!(present, ["modal", "fakery"]);
    }

    /// A provider with no record of its own is not torn down, and the runtime
    /// a record *does* name is the one that answers for it.
    #[test]
    fn resolution_follows_the_record_and_not_the_registry_order() {
        let directory = tempfile::tempdir().unwrap();
        let paths = paths(directory.path());
        let workspace_id = Uuid::new_v4();
        seed(&paths, "fakery", workspace_id, "shared");
        let registry = HostedRuntimeRegistry::new(vec![
            fake("modal", &paths, workspace_id, "shared"),
            fake("fakery", &paths, workspace_id, "shared"),
        ]);

        let records = list_records(&paths, workspace_id, "shared").unwrap();
        assert_eq!(
            registry.resolve(&records[0].provider).unwrap().provider(),
            "fakery"
        );
        let present = registry
            .holding_records(&records)
            .unwrap()
            .into_iter()
            .map(HostedRuntime::provider)
            .collect::<Vec<_>>();
        assert_eq!(present, ["fakery"]);
    }

    /// A record naming a provider this build cannot drive is reported, never
    /// guessed at and never skipped: it still describes a sandbox that bills.
    #[test]
    fn a_record_naming_an_undriveable_provider_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let paths = paths(directory.path());
        let workspace_id = Uuid::new_v4();
        seed(&paths, "modal", workspace_id, "shared");
        seed(&paths, "from-the-future", workspace_id, "shared");
        let registry =
            HostedRuntimeRegistry::new(vec![fake("modal", &paths, workspace_id, "shared")]);
        let records = list_records(&paths, workspace_id, "shared").unwrap();

        let refusals = [
            registry.resolve("from-the-future").err(),
            registry.holding_records(&records).err(),
        ];
        for error in refusals {
            let error = error.expect("an undriveable provider must be refused");
            assert_eq!(error.code, StackErrorCode::HostedRuntimeUnknown.code());
            assert!(
                error.message.contains("from-the-future")
                    && error.message.contains("may still be running"),
                "the refusal must name the provider and say the sandbox may live: {}",
                error.message
            );
        }
    }
}
