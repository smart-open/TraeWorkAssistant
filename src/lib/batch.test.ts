import { describe, expect, it } from 'vitest';
import { runBatch } from './batch';

describe('runBatch', () => {
  it('keeps going after one item fails and reports both sides', async () => {
    const done: string[] = [];
    const result = await runBatch(
      ['a', 'b', 'c'],
      (id) => id,
      async (id) => {
        done.push(id);
        if (id === 'b') throw new Error('boom');
      },
    );

    expect(done).toEqual(['a', 'b', 'c']);
    expect(result.succeeded).toEqual(['a', 'c']);
    expect(result.failed).toEqual([{ id: 'b', error: 'Error: boom' }]);
  });

  it('handles an empty selection', async () => {
    const result = await runBatch<string>([], (id) => id, async () => {});
    expect(result).toEqual({ succeeded: [], failed: [] });
  });
});
