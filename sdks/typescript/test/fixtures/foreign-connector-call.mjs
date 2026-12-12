// Calls an async-connector-backed persistence handle through an IshClient other than its owner (handle-ownership test).
import { IshClient, openStorageConnector } from "../../dist/index.js";
import { Op } from "../../dist/ops_gen.js";

const owner = new IshClient(), other = new IshClient();
const store = openStorageConnector(owner, {
  get: async () => null, put: async () => {}, putIf: async () => true, query: async () => [], delete: async () => false,
}, { mode: "Memory" });
try {
  other.invoke(Op.PersistenceTraceList, { handle: store.handle });
  console.log("no error");
} catch (error) {
  console.log(error.constructor.name, error.code, error.message);
} finally {
  store.close(); other.close(); owner.close();
}
