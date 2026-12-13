// JSON-RPC to the page's node: one HTTP request that carries a batch of calls. A batch counts as
// answered only when every call has a result; a call with an error, a missing or repeated answer,
// a request that fails, or an answer that does not arrive within the time limit fails the whole
// batch. The one exception is a call marked `mayRevert`, the page's run of a payment before the
// wallet sends it: the node's revert answer to that call stands in its place as a `Reverted`.

export class NodeError extends Error {}

/** How long the page waits for one answer of the engine or of the node, its body included, before
 * it counts the request as not answered. A node batch sent at the pay click took 441 ms median
 * from Seoul to Base Sepolia's public node, its CORS preflight included (docs/checkout-contract.md,
 * appendix, decision 9), and the engine's routes read one row; ten seconds is far past an answer
 * that is only slow, and short enough that the user soon gets a way to try again. */
export const ANSWER_TIME_LIMIT_MILLISECONDS = 10_000;

/** The signal that ends a request to the engine or the node at the time limit. */
export const answerTimeLimit = () => AbortSignal.timeout(ANSWER_TIME_LIMIT_MILLISECONDS);

/** The error code geth and anvil answer an `eth_call` with when the call reverted. */
export const EXECUTION_REVERTED = 3;

/** The result `nodeBatch` gives a `mayRevert` call that reverted: the revert data the node
 * answered with, hex text, or "0x" when it gave none. */
export class Reverted {
  constructor(data) {
    this.data = data;
  }
}

const JSON_RPC_VERSION = "2.0";

/** The results of `calls` ({method, params, mayRevert} each) in their order. */
export async function nodeBatch(url, calls) {
  const body = calls.map((call, id) => ({ jsonrpc: JSON_RPC_VERSION, id, method: call.method, params: call.params }));
  let answers;
  try {
    const response = await fetch(url, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(body),
      cache: "no-store",
      credentials: "omit",
      signal: answerTimeLimit(),
    });
    if (!response.ok) {
      throw new NodeError(`the node answered ${response.status}`);
    }
    answers = await response.json();
  } catch (error) {
    throw error instanceof NodeError ? error : new NodeError("the node did not answer");
  }
  if (!Array.isArray(answers) || answers.length !== calls.length) {
    throw new NodeError("the node answered another number of calls");
  }
  const results = new Array(calls.length);
  const answered = new Set();
  for (const answer of answers) {
    const id = answer?.id;
    if (!Number.isInteger(id) || id < 0 || id >= calls.length || answered.has(id)) {
      throw new NodeError("the node answered a call the page did not make");
    }
    answered.add(id);
    if (calls[id].mayRevert && answer.error?.code === EXECUTION_REVERTED) {
      results[id] = new Reverted(typeof answer.error.data === "string" ? answer.error.data : "0x");
      continue;
    }
    if (answer.error !== undefined || !Object.hasOwn(answer, "result")) {
      throw new NodeError("the node answered a call with an error");
    }
    results[id] = answer.result;
  }
  return results;
}
