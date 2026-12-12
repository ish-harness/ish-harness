// Test-harness glue (global namespace, because the upstream runner declares its classes there). The upstream test
// connector answers filtered queries itself (Query); the generated connector interface asks for Scan (a whole
// collection) and leaves filtering, ordering and limits to Rust, so the same rows serve as the scan.
using System.Text.Json;

sealed partial class ConformanceStorageConnector
{
    public IReadOnlyList<JsonElement> Scan(string collection) => Query(collection, default, null, false, null);

}
