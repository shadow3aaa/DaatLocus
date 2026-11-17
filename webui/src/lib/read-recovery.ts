/** Retry observations only; callers retain their own cursor and cancellation scope. */
export async function recoverRead<T>(read: () => Promise<T>, signal: AbortSignal, failed: (error: unknown) => void = () => {}, delay = 2000): Promise<T> {
  for (;;) {
    signal.throwIfAborted();
    try { const value = await read(); signal.throwIfAborted(); return value; }
    catch (error) {
      signal.throwIfAborted();
      failed(error);
      signal.throwIfAborted();
      const status = (error as { status?: number } | null)?.status;
      if (status && status < 500 && ![408, 429].includes(status)) throw error;
      await new Promise<void>((resolve, reject) => {
        const finish = () => { clearTimeout(timer); signal.removeEventListener("abort", abort); resolve(); };
        const abort = () => { clearTimeout(timer); signal.removeEventListener("abort", abort); reject(signal.reason); };
        const timer = setTimeout(finish, delay);
        signal.addEventListener("abort", abort, { once: true });
      });
    }
  }
}
