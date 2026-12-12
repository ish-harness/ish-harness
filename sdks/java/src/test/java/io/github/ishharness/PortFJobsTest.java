package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.*;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;
import java.nio.file.Path;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

/** Ported from OpsCoverageJobsTest: the async job lifecycle is owned by Rust. */
class PortFJobsTest {
  private static final ObjectMapper JSON = new ObjectMapper();

  private static JsonNode call(IshClient ish, String op, String handle, Object... kv) {
    ObjectNode node = JSON.createObjectNode().put("handle", handle);
    for (int i = 0; i < kv.length; i += 2) {
      if (kv[i + 1] instanceof Double d) node.put((String) kv[i], d);
      else node.put((String) kv[i], (String) kv[i + 1]);
    }
    return ish.invoke(op, node);
  }

  private static JsonNode job(JsonNode data) {
    JsonNode job = data.path("job");
    return job.isNull() || job.isMissingNode() ? null : job;
  }

  private static String launch(IshClient ish, String handle, String prompt) {
    return job(call(ish, "async_jobs.launch", handle, "subagent_name", "worker", "prompt", prompt)).path("job_id").asText();
  }

  @Test
  void unclaimedJobLifecycleIsOwnedByRust() {
    try (IshClient ish = IshClient.load()) {
      String h = ish.ops().asyncJobsCreate().handle();
      String id = launch(ish, h, "do the thing");
      assertFalse(id.isBlank());
      assertEquals(id, job(call(ish, "async_jobs.get", h, "job_id", id)).path("job_id").asText());
      assertNull(job(call(ish, "async_jobs.get", h, "job_id", "job_missing")));
      assertEquals(1, call(ish, "async_jobs.list", h).path("jobs").size());

      assertEquals(id, job(call(ish, "async_jobs.update", h, "job_id", id, "message", "halfway")).path("job_id").asText());
      assertEquals("failed", job(call(ish, "async_jobs.fail", h, "job_id", id, "error", "boom")).path("status").asText());
      assertEquals("failed", job(call(ish, "async_jobs.get", h, "job_id", id)).path("status").asText());

      String second = launch(ish, h, "another");
      assertEquals("cancelled", job(call(ish, "async_jobs.cancel", h, "job_id", second)).path("status").asText());

      String third = launch(ish, h, "reconcile me");
      IshException notInterrupted = assertThrows(IshException.class,
          () -> call(ish, "async_jobs.reconcile", h, "job_id", third, "outcome", "completed", "detail", "done elsewhere"));
      assertTrue(notInterrupted.getMessage().contains("is not interrupted"), notInterrupted.getMessage());
      assertEquals(3, call(ish, "async_jobs.list", h).path("jobs").size());
      ish.ops().handleClose(HandleCloseRequest.builder().handle(h).build());
    }
  }

  @Test
  void claimedJobLifecycleRequiresMatchingClaimToken(@TempDir Path dir) {
    try (IshClient ish = IshClient.load()) {
      String h = ish.ops().asyncJobsCreate(
          AsyncJobsCreateRequest.builder().dbPath(dir.resolve("jobs.sqlite").toString()).build()).handle();
      assertNull(job(call(ish, "async_jobs.claim", h, "worker_id", "worker-1")));
      String id = launch(ish, h, "claim me");
      JsonNode claimed = job(call(ish, "async_jobs.claim", h, "worker_id", "worker-1", "lease_seconds", 60.0));
      assertNotNull(claimed);
      assertEquals(id, claimed.path("job_id").asText());
      String token = claimed.path("claim").path("token").asText();
      assertFalse(token.isBlank());

      assertEquals(id, job(call(ish, "async_jobs.renew", h, "job_id", id, "worker_id", "worker-1", "claim_token", token,
          "lease_seconds", 120.0)).path("job_id").asText());
      call(ish, "async_jobs.release", h, "job_id", id, "worker_id", "worker-1", "claim_token", token);

      JsonNode again = job(call(ish, "async_jobs.claim", h, "worker_id", "worker-2"));
      assertEquals(id, again.path("job_id").asText());
      String token2 = again.path("claim").path("token").asText();
      assertThrows(IshException.class,
          () -> call(ish, "async_jobs.renew", h, "job_id", id, "worker_id", "worker-2", "claim_token", token));
      JsonNode guided = job(call(ish, "async_jobs.update_claimed", h, "job_id", id, "worker_id", "worker-2",
          "claim_token", token2, "message", "progress"));
      assertTrue(guided.path("prompt").asText().contains("progress"));
      // update_claimed hands the lease back, so the job must be claimed again.
      String token3 = job(call(ish, "async_jobs.claim", h, "worker_id", "worker-2")).path("claim").path("token").asText();
      JsonNode done = job(call(ish, "async_jobs.complete_claimed", h, "job_id", id, "worker_id", "worker-2",
          "claim_token", token3, "result", "result text"));
      assertEquals("completed", done.path("status").asText());

      String failId = launch(ish, h, "fail me");
      String failToken = job(call(ish, "async_jobs.claim", h, "worker_id", "worker-3")).path("claim").path("token").asText();
      assertEquals("failed", job(call(ish, "async_jobs.fail_claimed", h, "job_id", failId, "worker_id", "worker-3",
          "claim_token", failToken, "error", "bad")).path("status").asText());

      String cancelId = launch(ish, h, "cancel me");
      String cancelToken = job(call(ish, "async_jobs.claim", h, "worker_id", "worker-4")).path("claim").path("token").asText();
      assertEquals("cancelled", job(call(ish, "async_jobs.cancel_claimed", h, "job_id", cancelId, "worker_id", "worker-4",
          "claim_token", cancelToken)).path("status").asText());
      assertEquals(3, call(ish, "async_jobs.list", h).path("jobs").size());
      ish.ops().handleClose(HandleCloseRequest.builder().handle(h).build());
    }
  }
}
