import { expect, test } from "bun:test";
import { recoverRead } from "../src/lib/read-recovery";

test("failed reads recover and cancellation stops further reads", async () => {
  const controller = new AbortController();
  let attempts=0;
  const page = await recoverRead(async () => {
    if (++attempts === 1) throw {status:503};
    return {items:["next"],next:null};
  }, controller.signal, () => {}, 1);
  expect(page).toEqual({items:["next"],next:null});
  expect(attempts).toBe(2);
  let calls = 0;
  const cancelled = recoverRead(async () => { calls++; throw {status:503}; }, controller.signal, () => controller.abort(), 1);
  await expect(cancelled).rejects.toBeDefined();
  expect(calls).toBe(1);
});

test("cancellation during backoff clears the pending retry", async()=>{
  const controller=new AbortController();let calls=0;
  let failed!:()=>void;const observed=new Promise<void>(resolve=>failed=resolve);
  const pending=recoverRead(async()=>{calls++;throw {status:503};},controller.signal,failed);
  await observed;controller.abort();
  await expect(pending).rejects.toBeDefined();expect(calls).toBe(1);
});

test("authorization and invalid requests never retry", async () => {
  for (const status of [400,401,403,404,409,410,422]) {
    let calls = 0;
    const failure = {status};
    await expect(recoverRead(async () => { calls++; throw failure; }, new AbortController().signal, () => {}, 1)).rejects.toBe(failure);
    expect(calls).toBe(1);
  }
});
