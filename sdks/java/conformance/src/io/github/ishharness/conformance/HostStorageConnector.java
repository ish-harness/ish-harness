// HostStorageConnector.java is TEST-HARNESS GLUE: the host-side connector shape the upstream runner's own connector class
// implements. The generated SDK's connector interface is io.github.ishharness.StorageConnector.
package io.github.ishharness.conformance;

import com.fasterxml.jackson.databind.JsonNode;
import java.math.BigInteger;
import java.util.List;

public interface HostStorageConnector {
  JsonNode get(String collection, String key);

  void put(String collection, String key, JsonNode record);

  boolean putIfUnsigned(String collection, String key, JsonNode record, BigInteger expectedRevision);

  List<JsonNode> query(String collection, JsonNode filters, String orderBy, boolean descending, BigInteger limit);

  boolean delete(String collection, String key);
}
