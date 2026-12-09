import { describe, expect, it } from "vitest";
import { classifyWriteError } from "./errors";
import { withBusyRetry } from "./retry";

describe("write error classification", () => {
  it("classifies a busy node separately from a refusal", () => {
    expect(classifyWriteError("node refused work under pressure")).toBe("busy");
    expect(classifyWriteError("node returned HTTP 429")).toBe("busy");
    expect(classifyWriteError("the protocol refused the request: amount")).toBe(
      "rejected",
    );
    expect(classifyWriteError("deploy dep1 is listed in beef rejectedDeploys")).toBe(
      "rejected",
    );
  });

  it("classifies a duplicate or pending reply as unknown", () => {
    expect(classifyWriteError("the deploy is already known to the node")).toBe("unknown");
    expect(classifyWriteError("notProcessed: pooled")).toBe("unknown");
    expect(classifyWriteError("network error: connection reset")).toBe("unknown");
  });
});

describe("busy retry", () => {
  it("retries only busy and stops at three attempts", async () => {
    const sleep = async () => undefined;
    let calls = 0;
    await expect(
      withBusyRetry(
        async () => {
          calls += 1;
          throw new Error("node refused work under pressure");
        },
        { sleep },
      ),
    ).rejects.toThrow(/pressure/);
    expect(calls).toBe(3);
  });

  it("does not retry a refusal or an unknown outcome", async () => {
    const sleep = async () => undefined;
    let refusals = 0;
    await expect(
      withBusyRetry(
        async () => {
          refusals += 1;
          throw new Error("the protocol refused the request");
        },
        { sleep },
      ),
    ).rejects.toThrow(/refused/);
    expect(refusals).toBe(1);

    let unknowns = 0;
    await expect(
      withBusyRetry(
        async () => {
          unknowns += 1;
          throw new Error("network error: connection reset");
        },
        { sleep },
      ),
    ).rejects.toThrow(/connection reset/);
    expect(unknowns).toBe(1);
  });
});
