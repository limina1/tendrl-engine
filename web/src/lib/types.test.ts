import { describe, expect, it } from 'vitest';
import { setSingleTag, tagFromEvent, wireTag } from './types';

describe('event tags through the composer', () => {
	it('round-trips every row, commas and all', () => {
		for (const row of [
			['summary', 'One, two, and three'],
			['r', 'wss://x', 'read'],
			['image', 'https://x/a,b.png'],
			['-']
		]) {
			expect(wireTag(tagFromEvent(row))).toEqual({ name: row[0], values: row.slice(1) });
		}
	});

	it('sets, replaces in place and clears a single-value tag', () => {
		const tags = [['summary', 'a', 'b'], ['t', 'x'], ['summary', 'dup']].map(tagFromEvent);
		const set = setSingleTag(tags, 'summary', 'a, b');
		expect(set.map(wireTag)).toEqual([
			{ name: 'summary', values: ['a, b'] },
			{ name: 't', values: ['x'] }
		]);
		expect(setSingleTag(set, 'summary', ' ').map((t) => t.name)).toEqual(['t']);
		expect(setSingleTag([], 'image', 'u').map(wireTag)).toEqual([{ name: 'image', values: ['u'] }]);
	});
});
