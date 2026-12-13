import {
  CryptoSha256RequestForcedBackend,
  type AsyncJobsCancelResponse,
  type AsyncJobsCancelResponseJob,
  type AsyncJobsListResponseJobsItem,
  type CryptoSha256Request,
  type EventsPollRequest,
} from "../../dist/index.js";

// The named types every SDK declares (sdks/generator/schema_model.py): a nested object, an array item and a string enum
// have their own names; an enum field takes the enum member or its string value.
const byMember: CryptoSha256Request = { text: "x", forced_backend: CryptoSha256RequestForcedBackend.SoftwareScalar };
const byValue: CryptoSha256Request = { text: "x", forced_backend: "aarch64-crypto" };
const job: AsyncJobsCancelResponseJob = { job_id: "j", subagent_name: "s", prompt: "p", started_at: 0, status: "running", result: null, error: null, completed_at: null };
const cancelled: AsyncJobsCancelResponse = { job, added_by_a_newer_rust: 1 }; // an open schema keeps unknown members
const listed: AsyncJobsListResponseJobsItem[] = [job];
const poll: EventsPollRequest = { subscription: "s", wait_ms: 10 };
// @ts-expect-error a closed schema refuses a member it does not name
const refused: EventsPollRequest = { subscription: "s", wait_duration: 10 };
// @ts-expect-error an enum field refuses a value outside the enum
const outside: CryptoSha256Request = { text: "x", forced_backend: "other" };
void [byMember, byValue, cancelled, listed, poll, refused, outside];
