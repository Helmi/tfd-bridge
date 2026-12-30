import { describe, expect, it } from 'vitest';
import { linkedReplayName } from './linkedReplay';

describe('linkedReplayName', () => {
  it('reads the replay name from the query', () => {
    const name = '15.11.0.0/20261226_210626_PRSB720-Rodina_25_sea_hope.wowsreplay';
    expect(linkedReplayName(`?replay=${encodeURIComponent(name)}`)).toBe(name);
  });

  it('returns nothing without a usable name', () => {
    expect(linkedReplayName('')).toBeUndefined();
    expect(linkedReplayName('?replay=')).toBeUndefined();
    expect(linkedReplayName('?replay=%20')).toBeUndefined();
  });
});
