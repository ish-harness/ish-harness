"""ish.dto declares the named types every SDK declares (sdks/generator/schema_model.py): nested objects, array items and
string enums by `<Parent><Property>[Item]`, `extra` where the schema keeps unknown members, and the operation registries."""

from ish import dto


def test_nested_objects_and_items_are_their_named_classes():
    res = dto.AsyncJobsListResponse({"jobs": [{"job_id": "j1", "status": "running"}]})
    (job,) = res.jobs
    assert type(job) is dto.AsyncJobsListResponseJobsItem
    assert job.job_id == "j1"
    single = dto.AsyncJobsCancelResponse({"job": {"job_id": "j2"}})
    assert type(single.job) is dto.AsyncJobsCancelResponseJob


def test_string_enums_are_str_enums_and_fields_read_as_members():
    assert dto.CryptoSha256RequestForcedBackend.AARCH64_CRYPTO == "aarch64-crypto"
    req = dto.CryptoSha256Request(forced_backend="software-scalar")
    assert req.forced_backend is dto.CryptoSha256RequestForcedBackend.SOFTWARE_SCALAR
    assert dto.CryptoSha256Request(forced_backend="unknown-later").forced_backend == "unknown-later"


def test_extra_holds_the_members_an_open_schema_does_not_name():
    res = dto.AsyncJobsCancelResponse({"job": {}, "added_by_newer_rust": 1})
    assert res.extra == {"added_by_newer_rust": 1}
    res.extra = {"other": 2}
    assert dict(res) == {"job": {}, "other": 2}
    assert "extra" not in dto.EventsPollRequest.__annotations__  # a closed schema has no extra


def test_registries_name_every_operations_types():
    assert dto.REQUEST_TYPES["events.poll"] is dto.EventsPollRequest
    assert dto.RESPONSE_TYPES["events.poll"] is dto.EventsPollResponse
    assert dto.RESPONSE_TYPES["context.compact_messages"] is object  # not a JSON object: no named type
    assert not hasattr(dto, "ContextCompactMessagesResponse")
    assert "statistics.percentiles" not in dto.REQUEST_TYPES  # rust_internal: types only, no registry entry
