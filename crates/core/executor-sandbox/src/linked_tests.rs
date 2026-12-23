//! A run on a provider the host linked in: the sandbox it asks for, and
//! where its scopes are routed.

use std::time::Duration;

use executor::{Retention, ScopeSpec, ServiceSpec};
use ir::{ContainerOptions, RuntimeTarget, ScopeId};
use sandbox_driver::{Resources, SandboxSource, SnapshotId};
use testkit::RunDir;

use crate::routing::ProviderRegistrations;
use crate::{
    InProcessProviders, LinkedSandbox, RoutingExecutor, SandboxBackend, SandboxOptions,
    build_linked_spec,
};

fn linked() -> LinkedSandbox {
    let mut linked = LinkedSandbox::new("boat", SandboxSource::Snapshot {
        id: SnapshotId::try_new("boat-base").unwrap(),
    });
    let mut resources = Resources::default();
    resources.cpu_cores = Some(8);
    linked.resources = resources;
    linked.timers.ttl = Some(Duration::from_secs(3600));
    linked.working_directory = Some("/home/user/workspace".to_owned());
    linked.provider_config = serde_json::json!({ "type": "large" });
    linked
}

#[test]
fn a_process_scope_runs_directly_on_the_linked_sandbox() {
    let mut scope = ScopeSpec::new(ScopeId::new(1), "job");
    scope.env.insert("SCOPE_VALUE".into(), "scope".into());
    let labels = [("petri.run".to_owned(), "run-1".to_owned())];
    let spec = build_linked_spec(&scope, &labels, "petri-run-1-1", &linked()).unwrap();
    spec.validate().unwrap();
    assert!(matches!(&spec.source, SandboxSource::Snapshot { id } if id.as_str() == "boat-base"));
    assert_eq!(spec.name.as_deref(), Some("petri-run-1-1"));
    assert_eq!(spec.resources.cpu_cores, Some(8));
    assert_eq!(spec.timers.ttl, Some(Duration::from_secs(3600)));
    assert_eq!(
        spec.working_directory.as_deref(),
        Some("/home/user/workspace")
    );
    assert_eq!(spec.provider_config, serde_json::json!({ "type": "large" }));
    assert_eq!(spec.labels["petri.run"], "run-1");
    assert_eq!(spec.env["SCOPE_VALUE"], "scope");
    assert_eq!(spec.sandbox_kind, None, "the provider decides its own kind");
}

#[test]
fn containers_and_services_are_refused_on_a_linked_sandbox() {
    let mut scope = ScopeSpec::new(ScopeId::new(1), "job");
    scope.runtime.target = RuntimeTarget::Container {
        image:       "alpine:3.20".into(),
        options:     ContainerOptions::default(),
        credentials: None,
    };
    let error = build_linked_spec(&scope, &[], "name", &linked()).unwrap_err();
    assert!(error.to_string().contains("container target"), "{error}");

    let scope = ScopeSpec::new(ScopeId::new(1), "job")
        .with_services(vec![ServiceSpec::new("db", "postgres:16")]);
    let error = build_linked_spec(&scope, &[], "name", &linked()).unwrap_err();
    assert!(error.to_string().contains("services"), "{error}");
}

#[test]
fn the_backend_parses_and_prints_as_linked() {
    assert_eq!(
        "linked".parse::<SandboxBackend>(),
        Ok(SandboxBackend::Linked)
    );
    assert_eq!(SandboxBackend::Linked.to_string(), "linked");
    let error = "boat".parse::<SandboxBackend>().unwrap_err();
    assert!(error.contains("linked"), "{error}");
}

#[test]
fn scopes_go_to_the_linked_kind_the_host_named() {
    let dir = RunDir::new("linked");
    let router = RoutingExecutor::with_options(dir.path(), Retention::Never, SandboxOptions {
        backend: SandboxBackend::Linked,
        linked: Some(linked()),
        ..Default::default()
    })
    .with_in_process(InProcessProviders::new());
    let host = ScopeSpec::new(ScopeId::new(1), "job");
    assert_eq!(router.provider_kind_for(&host.runtime), "boat");
}

#[test]
fn a_linked_run_with_no_provider_named_fails_routably() {
    let dir = RunDir::new("linked");
    let router = RoutingExecutor::with_options(dir.path(), Retention::Never, SandboxOptions {
        backend: SandboxBackend::Linked,
        ..Default::default()
    });
    let host = ScopeSpec::new(ScopeId::new(1), "job");
    let kind = router.provider_kind_for(&host.runtime).to_owned();
    let error = ProviderRegistrations::linked(InProcessProviders::new())
        .get(&kind)
        .err()
        .expect("nothing is registered for an unnamed linked run");
    assert!(error.contains("names no provider"), "{error}");
}
