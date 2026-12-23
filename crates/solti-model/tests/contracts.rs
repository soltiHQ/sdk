//! Stable JSON contract checks, independent of the agent runtime.
use serde_json::{from_value, json, to_value};
use solti_model::{
    AgentId, Capability, CommandId, ModelError, Operation, Request, ResourceId, Revision, Version,
};

#[test]
fn typed_requests_preserve_wire_fields() {
    let key = ResourceId::new("host-1").unwrap();
    let op = Operation::new("file.ensure").unwrap();
    let version = Version::new(1).unwrap();
    let revision = Revision::new(9).unwrap();
    let apply = Request::apply(&key, &op, version, revision, [1, 3]).unwrap();
    let wire = json!({"type":"apply","id":"host-1","operation":"file.ensure","version":1,"revision":9,"input":[1,3]});
    assert_eq!(from_value::<Request>(wire.clone()).unwrap(), apply);
    assert_eq!(to_value(&apply).unwrap(), wire);
    assert_eq!(
        to_value(Request::remove(key, 10).unwrap()).unwrap(),
        json!({"type":"remove","id":"host-1","revision":10})
    );
    let id = CommandId::new("host-2").unwrap();
    assert_eq!(
        Request::run(&id, "exec", 1, ()).unwrap(),
        Request::run("host-2", "exec", 1, ()).unwrap()
    );
    assert_eq!(
        Request::status(&id).unwrap().id(),
        Request::cancel(id.clone()).unwrap().id()
    );
    let old = json!({"operation":"file.ensure","version":1,"kind":"resource"});
    let capability = from_value::<Capability>(old.clone()).unwrap();
    assert_eq!(capability.input_schema, None);
    assert_eq!(to_value(&capability).unwrap(), old);
}

#[test]
fn reject_invalid_identifiers_counters_and_raw_envelopes() {
    for bad in ["", "a b", "\n", "\t", "\u{0000}", "\u{2000}"] {
        assert!(AgentId::new(bad).is_err());
        assert!(from_value::<CommandId>(json!(bad)).is_err());
        assert!(Request::run(bad, "exec", 1, ()).is_err());
    }
    assert!(Operation::new("ç".repeat(129)).is_err());
    assert_eq!(Revision::new(0), Err(ModelError::InvalidRevision));
    assert!(from_value::<Version>(json!(0)).is_err());
    assert_eq!(
        Request::apply("host", "file", 0, 1, ()),
        Err(ModelError::InvalidVersion)
    );
    assert_eq!(Request::remove("host", 0), Err(ModelError::InvalidRevision));
    let malformed = from_value::<Request>(json!({"type":"status","id":"bad id"})).unwrap();
    assert_eq!(malformed.validate(), Err(ModelError::InvalidName));
    assert!(from_value::<Request>(json!({"type":"status","id":"ok","extra":true})).is_err());
}

#[test]
fn typed_results_distinguish_missing_unit_and_type_mismatch() {
    use solti_model::{Phase, Status};
    let mut status = Status::new("one".into(), None, Phase::Succeeded);
    assert_eq!(status.decode_output::<()>().unwrap(), None);
    status.output = Some(json!(null));
    assert_eq!(status.decode_output::<()>().unwrap(), Some(()));
    assert_eq!(status.decode_output::<u64>(), Err(ModelError::Decoding));
}
