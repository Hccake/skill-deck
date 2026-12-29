import { describe, expect, it } from 'vitest';
import { hasFailedMutationUnits } from '../install-workflow';

describe('install workflow model', () => {
  it('separates planned skips from interrupted writes', () => {
    expect(hasFailedMutationUnits({
      units: [{ status: 'succeeded' } as never, { status: 'skipped' } as never],
      warnings: [],
    })).toBe(false);
    expect(hasFailedMutationUnits({ units: [], warnings: [] })).toBe(false);
    expect(hasFailedMutationUnits({
      units: [{ status: 'notRun' } as never],
      warnings: [],
    })).toBe(true);
  });
});
