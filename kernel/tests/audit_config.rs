//! Audit configuration is available even without an archive or a model.
use hyperreactor_kernel::host::config::HostConfig;

#[test]
fn audit_config_parses_from_the_documented_json_section() {
    let config = HostConfig::from_json_str(r#"{"audit":{"query_enabled":true,"capacity":17}}"#)
        .expect("the documented audit section parses");
    assert!(config.audit.query_enabled);
    assert_eq!(config.audit.capacity, 17);
    let default = HostConfig::from_json_str("{}").expect("empty config");
    assert!(!default.audit.query_enabled);
    assert_eq!(default.audit.capacity, 4096);
    let unknown = HostConfig::from_json_str(r#"{"audit":{"query_enabled":true,"raw":true}}"#)
        .expect_err("unknown audit fields are rejected");
    assert!(
        unknown.iter().any(|error| error.path.contains("raw")),
        "{unknown:?}"
    );
}

#[test]
fn audit_capacity_accepts_both_limits_and_rejects_values_outside_them() {
    let mut config = HostConfig::default();
    config.device.url = "about:blank".into();
    config.audit.query_enabled = true;
    for capacity in [1, 65_536] {
        config.audit.capacity = capacity;
        config.resolve(1_000_000).expect("valid audit capacity");
    }
    for capacity in [0, 65_537] {
        config.audit.capacity = capacity;
        let errors = config
            .resolve(1_000_000)
            .expect_err("invalid audit capacity");
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0].path, "audit.capacity", "{errors:?}");
    }
}
