"""Regression tests for C# public API reflection extraction."""

import subprocess
import importlib.util
from pathlib import Path


ROOT = Path(__file__).resolve().parents[3]
INVENTORY_PATH = ROOT / "sdks/conformance/public_api_inventory.py"
SPEC = importlib.util.spec_from_file_location("public_api_inventory", INVENTORY_PATH)
assert SPEC is not None and SPEC.loader is not None
inventory = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(inventory)


def test_csharp_surface_extracts_indexers_operators_and_defaults(tmp_path: Path) -> None:
    project = tmp_path / "Fixture.csproj"
    project.write_text(
        "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup>"
        "<TargetFramework>net10.0</TargetFramework><ImplicitUsings>enable</ImplicitUsings>"
        "<Nullable>enable</Nullable></PropertyGroup></Project>\n"
    )
    (tmp_path / "Fixture.cs").write_text(
        """namespace InventoryFixture;
public sealed class Sample
{
    public int this[int index] { get => index; set { } }
    public static Sample operator +(Sample value, int amount) => value;
    public static implicit operator int(Sample value) => 0;
    public static string Echo(string prefix = "hello") => prefix;
}
"""
    )
    subprocess.run(
        ["dotnet", "build", str(project), "--configuration", "Release", "--nologo"],
        cwd=tmp_path,
        check=True,
        capture_output=True,
        text=True,
    )

    rows = inventory.csharp_surface(tmp_path / "bin/Release/net10.0/Fixture.dll")
    sample = next(row for row in rows if row["type"] == "Sample")
    members = sample["members"]

    indexer = next(member for member in members if member["kind"] == "property")
    assert indexer["name"] == "Item"
    assert indexer["parameters"] == [
        {
            "name": "index",
            "type": "System.Int32",
            "optional": False,
            "has_default": False,
            "default_value": None,
        }
    ]

    operator = next(member for member in members if member["name"] == "op_Addition")
    assert [parameter["name"] for parameter in operator["parameters"]] == ["value", "amount"]
    conversion = next(member for member in members if member["name"] == "op_Implicit")
    assert [parameter["name"] for parameter in conversion["parameters"]] == ["value"]

    echo = next(member for member in members if member["name"] == "Echo")
    assert echo["parameters"] == [
        {
            "name": "prefix",
            "type": "System.String",
            "optional": True,
            "has_default": True,
            "default_value": "hello",
        }
    ]
