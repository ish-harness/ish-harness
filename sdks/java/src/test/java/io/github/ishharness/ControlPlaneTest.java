package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import java.net.URI;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.net.http.HttpResponse;
import java.nio.file.Path;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

/** The ish-server control plane started through the generated ControlPlaneServer facade. */
class ControlPlaneTest {
  private static final String ADMIN_KEY = "java-sdk-control-plane-admin-key-0000001";

  @Test
  void startsOnAFreePortReportsStatusAndStops(@TempDir Path dir) throws Exception {
    try (IshClient ish = IshClient.load()) {
      Ops ops = ish.ops();
      ControlPlaneServer server = new ControlPlaneServer(
          ops, ControlPlaneStartRequest.builder().port(0L).workspace(dir.toString()).adminApiKey(ADMIN_KEY).build());
      ControlPlaneStatusResponse status = server.status();
      assertTrue(status.running());
      assertTrue(status.port() > 0);
      assertEquals(server.url(), status.url());
      assertEquals(server.address(), status.address());
      assertEquals(server.handle(), status.handle());
      HttpResponse<String> health = HttpClient.newHttpClient().send(
          HttpRequest.newBuilder(URI.create(server.url() + "/")).header("Accept", "application/json").build(),
          HttpResponse.BodyHandlers.ofString());
      assertEquals(200, health.statusCode());
      server.close();
      assertThrows(IshException.class, server::status);
      ControlPlaneStopResponse again = ops.controlPlaneStop(ControlPlaneStopRequest.builder().handle(server.handle()).build());
      assertFalse(again.stopped());
      assertFalse(again.drained());
    }
  }

  @Test
  void rejectsAnInvalidPort() {
    try (IshClient ish = IshClient.load()) {
      IshException error = assertThrows(IshException.class, () -> new ControlPlaneServer(
          ish.ops(), ControlPlaneStartRequest.builder().port(70000L).adminApiKey(ADMIN_KEY).build()));
      assertEquals("invalid_argument", error.code());
    }
  }

  @Test
  void withoutAKeyRustGeneratesOne(@TempDir Path dir) throws Exception {
    org.junit.jupiter.api.Assumptions.assumeTrue(System.getenv("ISH_ADMIN_API_KEY") == null, "Rust would use ISH_ADMIN_API_KEY");
    try (IshClient ish = IshClient.load()) {
      Ops ops = ish.ops();
      try (ControlPlaneServer server = new ControlPlaneServer(
          ops, ControlPlaneStartRequest.builder().port(0L).workspace(dir.toString()).build())) {
        assertEquals(64, server.adminApiKey().length());
        HttpResponse<String> status = HttpClient.newHttpClient().send(
            HttpRequest.newBuilder(URI.create(server.url() + "/api/status"))
                .header("Authorization", "Bearer " + server.adminApiKey()).build(),
            HttpResponse.BodyHandlers.ofString());
        assertEquals(200, status.statusCode());
      }
      try (ControlPlaneServer explicit = new ControlPlaneServer(ops, ControlPlaneStartRequest.builder()
          .port(0L).workspace(dir.toString()).databasePath("b.sqlite3").adminApiKey(ADMIN_KEY).build())) {
        assertNull(explicit.adminApiKey());
      }
    }
  }
}
