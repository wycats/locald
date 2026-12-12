use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::json;

use super::*;
use crate::{
    AbsolutePath, AcquisitionAttemptHandle, BindingRevision, DaemonEpoch, LeaseHandle,
    ProjectInstanceId, RebindAttemptHandle, ScalarError, SemanticOrigin, ServiceName,
};

fn epoch() -> DaemonEpoch {
    DaemonEpoch::from_bytes([1; 16])
}

fn acquisition_handle() -> AcquisitionAttemptHandle {
    AcquisitionAttemptHandle::from_repeated_byte(2, 32)
}

fn lease_handle() -> LeaseHandle {
    LeaseHandle::from_repeated_byte(3, 32)
}

fn rebind_handle() -> RebindAttemptHandle {
    RebindAttemptHandle::from_repeated_byte(4, 32)
}

fn project_instance_id() -> Result<ProjectInstanceId, ScalarError> {
    ProjectInstanceId::parse("550e8400-e29b-41d4-a716-446655440000")
}

fn origin() -> Result<SemanticOrigin, ScalarError> {
    SemanticOrigin::parse("https://workbench.exo.localhost")
}

#[test]
fn begin_acquisition_has_the_exact_golden_shape() -> Result<(), Box<dyn std::error::Error>> {
    let request = RequestEnvelope::v1(
        epoch(),
        PublisherRequest::BeginAcquisition(BeginAcquisitionArguments {
            expected_project_instance_id: ProjectInstanceId::parse(
                "550e8400-e29b-41d4-a716-446655440000",
            )?,
            project_locator: AbsolutePath::parse("/work/project")?,
            service_name: ServiceName::parse("workbench")?,
            replace_terminal_attempt_handle: None,
        }),
    );
    assert_eq!(
        serde_json::to_value(request)?,
        json!({
            "protocol_version": 1,
            "daemon_epoch": URL_SAFE_NO_PAD.encode([1; 16]),
            "operation": "begin_acquisition",
            "arguments": {
                "expected_project_instance_id": "550e8400-e29b-41d4-a716-446655440000",
                "project_locator": "/work/project",
                "service_name": "workbench"
            }
        })
    );
    Ok(())
}

#[test]
fn request_round_trip_preserves_exact_operation() -> Result<(), Box<dyn std::error::Error>> {
    let request = RequestEnvelope::v1(
        epoch(),
        PublisherRequest::Acquire(AcquireArguments {
            acquisition_attempt_handle: acquisition_handle(),
            acknowledged_origin: SemanticOrigin::parse("https://workbench.exo.localhost")?,
        }),
    );
    let bytes = serde_json::to_vec(&request)?;
    assert_eq!(serde_json::from_slice::<RequestEnvelope>(&bytes)?, request);
    Ok(())
}

#[test]
fn request_and_argument_unknown_fields_are_rejected() {
    let handle = acquisition_handle();
    let epoch = epoch();
    let envelope_extra = json!({
        "protocol_version": 1,
        "daemon_epoch": epoch.expose_secret(),
        "operation": "acquire",
        "arguments": {
            "acquisition_attempt_handle": handle.expose_secret(),
            "acknowledged_origin": "https://workbench.exo.localhost"
        },
        "extra": true
    });
    assert!(serde_json::from_value::<RequestEnvelope>(envelope_extra).is_err());

    let argument_extra = json!({
        "protocol_version": 1,
        "daemon_epoch": epoch.expose_secret(),
        "operation": "acquire",
        "arguments": {
            "acquisition_attempt_handle": handle.expose_secret(),
            "acknowledged_origin": "https://workbench.exo.localhost",
            "port": 4000
        }
    });
    assert!(serde_json::from_value::<RequestEnvelope>(argument_extra).is_err());
}

#[test]
fn duplicate_argument_fields_and_explicit_null_options_are_rejected() {
    let epoch = epoch();
    let handle = acquisition_handle();
    let duplicate = format!(
        r#"{{
            "protocol_version":1,
            "daemon_epoch":"{}",
            "operation":"acquire",
            "arguments":{{
                "acquisition_attempt_handle":"{}",
                "acknowledged_origin":"https://workbench.exo.localhost",
                "acknowledged_origin":"https://other.exo.localhost"
            }}
        }}"#,
        epoch.expose_secret(),
        handle.expose_secret(),
    );
    assert!(serde_json::from_str::<RequestEnvelope>(&duplicate).is_err());

    let explicit_null = format!(
        r#"{{
            "protocol_version":1,
            "daemon_epoch":"{}",
            "operation":"begin_acquisition",
            "arguments":{{
                "expected_project_instance_id":"550e8400-e29b-41d4-a716-446655440000",
                "project_locator":"/work/project",
                "service_name":"workbench",
                "replace_terminal_attempt_handle":null
            }}
        }}"#,
        epoch.expose_secret(),
    );
    assert!(serde_json::from_str::<RequestEnvelope>(&explicit_null).is_err());
}

#[test]
fn success_and_error_response_shapes_are_exclusive() -> Result<(), Box<dyn std::error::Error>> {
    let success = ResponseEnvelope::success(
        epoch(),
        RenewResult::new(
            BindingRevision::new(1)?,
            10_000,
            30_000,
            PublicationState::CheckingEndpoint,
        )?,
    );
    let bytes = serde_json::to_vec(&success)?;
    assert_eq!(
        serde_json::from_slice::<ResponseEnvelope<RenewResult>>(&bytes)?,
        success
    );

    let invalid = json!({
        "protocol_version": 1,
        "daemon_epoch": epoch().expose_secret(),
        "status": "ok",
        "result": {
            "binding_revision": 1,
            "renew_after_ms": 10000,
            "expires_in_ms": 30000,
            "publication_state": "checking_endpoint"
        },
        "error": {
            "code": "internal",
            "message": "no",
            "retry": "after_external_change"
        }
    });
    assert!(serde_json::from_value::<ResponseEnvelope<RenewResult>>(invalid).is_err());
    Ok(())
}

#[test]
fn response_result_duplicates_and_explicit_null_members_are_rejected() {
    let epoch = epoch();
    let duplicate = format!(
        r#"{{
            "protocol_version":1,
            "daemon_epoch":"{}",
            "status":"ok",
            "result":{{
                "binding_revision":1,
                "renew_after_ms":10000,
                "renew_after_ms":9000,
                "expires_in_ms":30000,
                "publication_state":"checking_endpoint"
            }}
        }}"#,
        epoch.expose_secret(),
    );
    assert!(serde_json::from_str::<ResponseEnvelope<RenewResult>>(&duplicate).is_err());

    for wire in [
        format!(
            r#"{{"protocol_version":1,"daemon_epoch":"{}","status":"ok","result":null}}"#,
            epoch.expose_secret(),
        ),
        format!(
            r#"{{"protocol_version":1,"daemon_epoch":"{}","status":"ok","result":{{"released":true}},"error":null}}"#,
            epoch.expose_secret(),
        ),
        format!(
            r#"{{"protocol_version":1,"daemon_epoch":"{}","status":"error","result":null,"error":{{"code":"internal","message":"failed","retry":"after_external_change"}}}}"#,
            epoch.expose_secret(),
        ),
    ] {
        assert!(serde_json::from_str::<ResponseEnvelope<ReleaseResult>>(&wire).is_err());
    }
}

#[test]
fn result_objects_reject_unknown_fields_and_invalid_constants() {
    let extra = json!({
        "binding_revision": 1,
        "renew_after_ms": 10000,
        "expires_in_ms": 30000,
        "publication_state": "checking_endpoint",
        "pid": 42
    });
    assert!(serde_json::from_value::<RenewResult>(extra).is_err());
    assert!(serde_json::from_value::<ReleaseResult>(json!({"released": false})).is_err());

    let info = json!({
        "protocol_version": 1,
        "daemon_epoch": epoch().expose_secret(),
        "publisher_socket": "/tmp/locald-publisher.sock",
        "preparation_timeout_ms": 60000,
        "attempt_ttl_ms": 15000,
        "lease_ttl_ms": 30000,
        "renew_target_ms": 9999,
        "wait_timeout_ms": 30000,
        "frame_timeout_ms": 5000
    });
    assert!(serde_json::from_value::<PublishedEndpointProtocolInfo>(info).is_err());
}

#[test]
fn attempt_result_constructors_accept_exact_timing_boundaries()
-> Result<(), Box<dyn std::error::Error>> {
    for attempt_expires_in_ms in [1, ATTEMPT_TTL_MS] {
        let acquisition = BeginAcquisitionResult::new(
            acquisition_handle(),
            project_instance_id()?,
            origin()?,
            attempt_expires_in_ms,
            AttemptState::Pending,
        )?;
        assert_eq!(acquisition.attempt_expires_in_ms(), attempt_expires_in_ms);
        assert_eq!(
            acquisition.expected_project_instance_id(),
            project_instance_id()?
        );

        let rebind = BeginRebindResult::new(
            rebind_handle(),
            origin()?,
            attempt_expires_in_ms,
            AttemptState::Terminal,
        )?;
        assert_eq!(rebind.attempt_expires_in_ms(), attempt_expires_in_ms);
    }
    Ok(())
}

#[test]
fn attempt_results_reject_expired_and_overlong_values() -> Result<(), Box<dyn std::error::Error>> {
    for invalid in [0, ATTEMPT_TTL_MS + 1] {
        assert_eq!(
            BeginAcquisitionResult::new(
                acquisition_handle(),
                project_instance_id()?,
                origin()?,
                invalid,
                AttemptState::Pending,
            ),
            Err(ResultValidationError::AttemptExpiresInOutOfRange {
                actual: invalid,
                maximum: ATTEMPT_TTL_MS,
            })
        );
        assert!(
            serde_json::from_value::<BeginAcquisitionResult>(json!({
                "acquisition_attempt_handle": acquisition_handle().expose_secret(),
                "expected_project_instance_id": project_instance_id()?.to_string(),
                "origin": origin()?.as_str(),
                "attempt_expires_in_ms": invalid,
                "attempt_state": "pending"
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<BeginRebindResult>(json!({
                "rebind_attempt_handle": rebind_handle().expose_secret(),
                "origin": origin()?.as_str(),
                "attempt_expires_in_ms": invalid,
                "attempt_state": "pending"
            }))
            .is_err()
        );
    }
    Ok(())
}

#[test]
fn lease_result_constructors_accept_exact_timing_boundaries()
-> Result<(), Box<dyn std::error::Error>> {
    let acquire = AcquireResult::new(
        lease_handle(),
        BindingRevision::new(1)?,
        origin()?,
        0,
        1,
        PublicationState::CheckingEndpoint,
    )?;
    assert_eq!(acquire.renew_after_ms(), 0);
    assert_eq!(acquire.expires_in_ms(), 1);

    let renew = RenewResult::new(
        BindingRevision::new(1)?,
        RENEW_TARGET_MS,
        LEASE_TTL_MS,
        PublicationState::Ready,
    )?;
    assert_eq!(renew.renew_after_ms(), RENEW_TARGET_MS);
    assert_eq!(renew.expires_in_ms(), LEASE_TTL_MS);

    let rebind = RebindResult::new(
        lease_handle(),
        BindingRevision::new(2)?,
        origin()?,
        1,
        1,
        PublicationState::EndpointUnhealthy,
    )?;
    assert_eq!(rebind.renew_after_ms(), rebind.expires_in_ms());
    Ok(())
}

#[test]
fn lease_result_constructors_report_each_timing_violation() -> Result<(), Box<dyn std::error::Error>>
{
    assert_eq!(
        RenewResult::new(BindingRevision::new(1)?, 0, 0, PublicationState::Ready,),
        Err(ResultValidationError::LeaseExpiresInOutOfRange {
            actual: 0,
            maximum: LEASE_TTL_MS,
        })
    );
    assert_eq!(
        RenewResult::new(
            BindingRevision::new(1)?,
            0,
            LEASE_TTL_MS + 1,
            PublicationState::Ready,
        ),
        Err(ResultValidationError::LeaseExpiresInOutOfRange {
            actual: LEASE_TTL_MS + 1,
            maximum: LEASE_TTL_MS,
        })
    );
    assert_eq!(
        RenewResult::new(
            BindingRevision::new(1)?,
            RENEW_TARGET_MS + 1,
            LEASE_TTL_MS,
            PublicationState::Ready,
        ),
        Err(ResultValidationError::RenewAfterExceedsTarget {
            actual: RENEW_TARGET_MS + 1,
            maximum: RENEW_TARGET_MS,
        })
    );
    assert_eq!(
        RenewResult::new(BindingRevision::new(1)?, 2, 1, PublicationState::Ready,),
        Err(ResultValidationError::RenewAfterExceedsExpiry {
            renew_after_ms: 2,
            expires_in_ms: 1,
        })
    );
    Ok(())
}

#[test]
fn lease_result_constructors_reject_impossible_live_authority()
-> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(
        AcquireResult::new(
            lease_handle(),
            BindingRevision::new(2)?,
            origin()?,
            RENEW_TARGET_MS,
            LEASE_TTL_MS,
            PublicationState::Ready,
        ),
        Err(ResultValidationError::InitialBindingRevision { actual: 2 })
    );

    for publication_state in [
        PublicationState::WaitingForPublisher,
        PublicationState::InstanceMissing,
    ] {
        assert_eq!(
            AcquireResult::new(
                lease_handle(),
                BindingRevision::new(1)?,
                origin()?,
                RENEW_TARGET_MS,
                LEASE_TTL_MS,
                publication_state,
            ),
            Err(ResultValidationError::InactivePublicationState {
                state: publication_state,
            })
        );
        assert_eq!(
            RenewResult::new(
                BindingRevision::new(1)?,
                RENEW_TARGET_MS,
                LEASE_TTL_MS,
                publication_state,
            ),
            Err(ResultValidationError::InactivePublicationState {
                state: publication_state,
            })
        );
        assert_eq!(
            RebindResult::new(
                lease_handle(),
                BindingRevision::new(2)?,
                origin()?,
                RENEW_TARGET_MS,
                LEASE_TTL_MS,
                publication_state,
            ),
            Err(ResultValidationError::InactivePublicationState {
                state: publication_state,
            })
        );
    }
    Ok(())
}

#[test]
fn every_lease_result_rejects_invalid_wire_timing() -> Result<(), ScalarError> {
    let acquire = json!({
        "lease_handle": lease_handle().expose_secret(),
        "binding_revision": 1,
        "origin": origin()?.as_str(),
        "renew_after_ms": 2,
        "expires_in_ms": 1,
        "publication_state": "checking_endpoint"
    });
    assert!(serde_json::from_value::<AcquireResult>(acquire).is_err());

    let renew = json!({
        "binding_revision": 1,
        "renew_after_ms": RENEW_TARGET_MS + 1,
        "expires_in_ms": LEASE_TTL_MS,
        "publication_state": "ready"
    });
    assert!(serde_json::from_value::<RenewResult>(renew).is_err());

    let rebind = json!({
        "lease_handle": lease_handle().expose_secret(),
        "binding_revision": 2,
        "origin": origin()?.as_str(),
        "renew_after_ms": 0,
        "expires_in_ms": 0,
        "publication_state": "endpoint_unhealthy"
    });
    assert!(serde_json::from_value::<RebindResult>(rebind).is_err());
    Ok(())
}

#[test]
fn acquire_wire_rejects_noninitial_revision_and_unleased_state() -> Result<(), ScalarError> {
    let base = json!({
        "lease_handle": lease_handle().expose_secret(),
        "binding_revision": 2,
        "origin": origin()?.as_str(),
        "renew_after_ms": RENEW_TARGET_MS,
        "expires_in_ms": LEASE_TTL_MS,
        "publication_state": "ready"
    });
    assert!(serde_json::from_value::<AcquireResult>(base).is_err());

    let unleased = json!({
        "lease_handle": lease_handle().expose_secret(),
        "binding_revision": 1,
        "origin": origin()?.as_str(),
        "renew_after_ms": RENEW_TARGET_MS,
        "expires_in_ms": LEASE_TTL_MS,
        "publication_state": "waiting_for_publisher"
    });
    assert!(serde_json::from_value::<AcquireResult>(unleased).is_err());
    Ok(())
}

#[test]
fn validated_results_preserve_the_exact_json_field_shapes() -> Result<(), Box<dyn std::error::Error>>
{
    let begin = BeginAcquisitionResult::new(
        acquisition_handle(),
        project_instance_id()?,
        origin()?,
        ATTEMPT_TTL_MS,
        AttemptState::Pending,
    )?;
    assert_eq!(
        serde_json::to_value(begin)?,
        json!({
            "acquisition_attempt_handle": acquisition_handle().expose_secret(),
            "expected_project_instance_id": project_instance_id()?.to_string(),
            "origin": origin()?.as_str(),
            "attempt_expires_in_ms": ATTEMPT_TTL_MS,
            "attempt_state": "pending"
        })
    );

    let acquire = AcquireResult::new(
        lease_handle(),
        BindingRevision::new(1)?,
        origin()?,
        RENEW_TARGET_MS,
        LEASE_TTL_MS,
        PublicationState::Ready,
    )?;
    assert_eq!(
        serde_json::to_value(acquire)?,
        json!({
            "lease_handle": lease_handle().expose_secret(),
            "binding_revision": 1,
            "origin": origin()?.as_str(),
            "renew_after_ms": RENEW_TARGET_MS,
            "expires_in_ms": LEASE_TTL_MS,
            "publication_state": "ready"
        })
    );
    Ok(())
}

#[test]
fn handle_debug_output_never_contains_wire_authority() {
    let handle = lease_handle();
    assert!(!format!("{handle:?}").contains(handle.expose_secret()));
}
