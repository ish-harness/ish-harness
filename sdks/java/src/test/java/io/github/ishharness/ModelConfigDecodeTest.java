package io.github.ishharness;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import com.fasterxml.jackson.databind.ObjectMapper;
import com.sun.net.httpserver.HttpServer;
import io.github.ishharness.errors.IshError;
import io.github.ishharness.internal.ModelConfigCodec;
import java.net.InetSocketAddress;
import java.nio.charset.StandardCharsets;
import org.junit.jupiter.api.Test;

/** A model configuration read from JSON: a name the type lacks reaches Rust as written and is refused there; Rust gets `extra` as that member. */
class ModelConfigDecodeTest {
  @Test
  void aNameAModelConfigurationReadFromJsonLacksIsRefused() throws Exception {
    String[] run = runDecoded("\"modle\":1");
    assertTrue(run[1].contains("unknown option 'modle'"), run[1]);
    assertEquals("", run[0]);
  }

  @Test
  void rustGetsTheExtraOfAModelConfigurationReadFromJsonAsExtra() throws Exception {
    String[] run = runDecoded("\"extra\":{\"temperature\":1}");
    assertTrue(run[1].contains("extra member 'temperature' collides"), run[1]);
    assertEquals("", run[0]);
  }

  @Test
  void aNullExtraReadFromJsonIsNoExtra() throws Exception {
    String[] run = runDecoded("\"extra\":null");
    assertTrue(run[0].contains("\"model\":\"m\""), run[1] + ": " + run[0]);
  }

  /** Runs an agent with the configuration `member` is added to; answers the provider's requests and the run's error. */
  private static String[] runDecoded(String member) throws Exception {
    StringBuffer sent = new StringBuffer();
    HttpServer provider = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
    provider.createContext("/", call -> {
      sent.append(new String(call.getRequestBody().readAllBytes(), StandardCharsets.UTF_8));
      call.sendResponseHeaders(400, -1);
      call.close();
    });
    provider.start();
    try {
      String url = "http://127.0.0.1:" + provider.getAddress().getPort() + "/v1";
      var config = ModelConfigCodec.decode(new ObjectMapper().readTree(
          "{\"provider\":\"openai_chat\",\"name\":\"m\",\"api_key\":\"fixture\",\"base_url\":\"" + url + "\"," + member + "}"));
      IshError error = assertThrows(IshError.class, () -> new Agent().withModelConfig(config).run("hi"));
      return new String[] {sent.toString(), error.getMessage()};
    } finally {
      provider.stop(0);
    }
  }
}
