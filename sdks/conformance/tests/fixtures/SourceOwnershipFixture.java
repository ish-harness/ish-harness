// Fixture for test_source_ownership.py (the Java checker paths); not part of any SDK.
package fixture;

public final class SourceOwnershipFixture {
  public String caseId(String id) {
    return call("eval.case_id", id);
  }

  public String runHostStep(String id) {
    return id;
  }

  private String call(String operation, String payload) {
    return operation + payload;
  }

  public static final class BlobTable {
    public String get(String ref) {
      return call("data.blob.get", ref);
    }

    private static String call(String operation, String payload) {
      return operation + payload;
    }
  }

  public static final class ObjectTable {
    public String get(String ref) {
      return call("data.object.get", ref);
    }

    private static String call(String operation, String payload) {
      return operation + payload;
    }
  }
}
