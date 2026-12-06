package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import java.math.BigInteger;
import java.util.List;

/** Thread-safe host record store; putIf must atomically compare revisions. */
public interface StorageConnector {
  JsonNode get(String collection, String key);
  void put(String collection, String key, JsonNode record);
  boolean putIfUnsigned(String collection, String key, JsonNode record, BigInteger expectedRevision);
  List<JsonNode> queryWide(String collection, JsonNode filters, String orderBy, boolean descending, BigInteger limit);
  boolean delete(String collection, String key);
}
