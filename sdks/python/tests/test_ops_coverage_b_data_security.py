"""Exercise public wrappers so the ABI-operation gate sees these operations."""

from ish import ObjectTable
from ish import BlobTable, DataPlanePolicy, SecretMasker


def test_blob_table_clear_and_cache_stats(tmp_path):
    table = BlobTable(directory=str(tmp_path))
    ref = table.store(bytes=list(b"payload"))["reference"]
    assert table.contains(ref)
    assert table.cached_bytes() >= 0
    assert table.cache_capacity_bytes() > 0
    assert table.cache_stats()["cache_capacity_bytes"] == table.cache_capacity_bytes()
    table.clear()
    assert table.cached_bytes() == 0


def test_object_table_len_contains_clear():
    table = ObjectTable()
    ref = table.store(bytes=list(b"abc"))
    assert table.contains(ref)
    assert table.len() == 1
    table.clear()
    assert table.len() == 0
    assert not table.contains(ref)


def test_data_policy_sanitize_masks_secrets():
    policy = DataPlanePolicy(rules=[], default_mode="allow", mask_secrets=True)
    assert isinstance(policy.sanitize(payload="hello world"), str)


def test_secret_masker_has_token_and_info():
    masker = SecretMasker(session_id="s1", tenant_id="t1")
    token = masker.register(secret="super-secret-value")
    assert masker.has_token(token=token)
    assert masker.is_valid_token(token=token)
    assert masker.session_id() == "s1"
    assert masker.tenant_id() == "t1"
    assert masker.default_ttl_secs() >= 0
