// Test helper: a request-based test model object ({ generate(request, signal), options? }) as the HostModelProvider a
// run takes. generate is looked up per request, so a test may swap it.
import { HostModelProvider } from "../../dist/index.js";

export const hostModel = (model) =>
  model instanceof HostModelProvider ? model : new HostModelProvider((request, signal) => model.generate(request, signal), model.options);
