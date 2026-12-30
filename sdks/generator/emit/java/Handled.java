package io.github.ishharness.internal;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.node.JsonNodeFactory;
import java.util.function.Supplier;

/** A class that owns a Rust handle. The handle is private state: its id is no part of the class's public surface. */
public abstract class Handled {
  /** Where the id comes from (set by the class): it makes the handle first when there is none yet. */
  protected Supplier<String> handleSource;

  /** The handle id an object passes to Rust. */
  public static String id(Handled owner) {
    return owner.handleSource.get();
  }

  /** The handle id as a member's value. */
  public static JsonNode wire(Handled owner) {
    return JsonNodeFactory.instance.textNode(id(owner));
  }
}
