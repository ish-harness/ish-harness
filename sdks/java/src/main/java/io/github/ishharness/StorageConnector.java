package io.github.ishharness;

import com.fasterxml.jackson.databind.JsonNode;
import java.math.BigInteger;
import java.util.List;

/** Thread-safe host record store; putIf must atomically compare revisions. */
public interface StorageConnector {
  JsonNode get(String collection, String key);
  void put(String collection, String key, JsonNode record);
  boolean putIf(String collection, String key, JsonNode record, Long expectedRevision);
  List<JsonNode> query(String collection, JsonNode filters, String orderBy, boolean descending, Integer limit);

  /** Exact-u64 CAS extension. Existing implementations keep working for signed-long revisions. */
  default boolean putIfUnsigned(String collection, String key, JsonNode record, BigInteger expectedRevision) {
    if (expectedRevision == null) return putIf(collection, key, record, null);
    if (expectedRevision.signum() < 0 || expectedRevision.bitLength() > 64) {
      throw new IllegalArgumentException("expectedRevision must be an unsigned 64-bit integer");
    }
    if (expectedRevision.bitLength() > 63) {
      throw new IllegalArgumentException("StorageConnector must override putIfUnsigned for revisions above Long.MAX_VALUE");
    }
    return putIf(collection, key, record, expectedRevision.longValueExact());
  }

  /** Exact unsigned-64-bit query limit extension. */
  default List<JsonNode> queryWide(String collection, JsonNode filters, String orderBy, boolean descending, BigInteger limit) {
    if (limit == null) return query(collection, filters, orderBy, descending, null);
    if (limit.signum() < 0 || limit.bitLength() > 64) {
      throw new IllegalArgumentException("limit must be an unsigned 64-bit integer");
    }
    if (limit.bitLength() > 31) {
      throw new IllegalArgumentException("StorageConnector must override queryWide for limits above Integer.MAX_VALUE");
    }
    return query(collection, filters, orderBy, descending, limit.intValueExact());
  }

  boolean delete(String collection, String key);
}
