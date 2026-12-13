from ish.functions import abi_schema, abi_validate, crypto_info, sha256


def test_crypto_helpers_use_shared_rust_operations() -> None:
    assert (
        sha256(text="hello")
        == "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
    )
    assert isinstance(crypto_info()["backend"], str)


def test_abi_schema_and_validation_use_shared_rust_operations() -> None:
    assert abi_schema(operation="crypto.sha256")["operation"] == "crypto.sha256"
    assert abi_validate(operation="crypto.sha256", payload={"text": "hello"})["valid"] is True
    invalid = abi_validate(operation="crypto.sha256", payload={"text": 1})
    assert invalid["schema_available"] is True
    assert invalid["valid"] is False
    assert invalid["errors"]
