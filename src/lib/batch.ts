export interface BatchOutcome {
  succeeded: string[];
  failed: Array<{ id: string; error: string }>;
}

/**
 * 顺序执行批量操作：单个账号失败不阻断其余账号，失败项带原始错误回传供重试。
 * 删除/切换等有本机副作用的操作刻意不并发，避免共享 vault 写冲突。
 */
export async function runBatch<T>(
  items: T[],
  getId: (item: T) => string,
  op: (item: T) => Promise<void>,
): Promise<BatchOutcome> {
  const succeeded: string[] = [];
  const failed: Array<{ id: string; error: string }> = [];

  for (const item of items) {
    const id = getId(item);
    try {
      await op(item);
      succeeded.push(id);
    } catch (err) {
      failed.push({ id, error: String(err) });
    }
  }

  return { succeeded, failed };
}
