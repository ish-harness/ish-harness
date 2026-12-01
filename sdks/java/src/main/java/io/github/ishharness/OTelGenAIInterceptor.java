package io.github.ishharness;

/** OpenLLMetry GenAI conventions and hosted exporter presets over the shared Rust exporter. */
public final class OTelGenAIInterceptor extends OTelInterceptor {
  public OTelGenAIInterceptor(IshClient client) {
    this(client, new Options(), null, null, null);
  }

  public OTelGenAIInterceptor(IshClient client, Options options) {
    this(client, options, null, null, null);
  }

  public OTelGenAIInterceptor(
      IshClient client, Options options, String preset, String apiKey, String secretKey) {
    super(client, options, true, preset, apiKey, secretKey);
  }
}
