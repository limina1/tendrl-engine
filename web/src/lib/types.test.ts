import { describe, expect, it } from 'vitest';
import {
	fieldFits,
	OPTIONAL_TAGS,
	overrideTag,
	setMultiTag,
	setSingleTag,
	tagFromEvent,
	wireTag
} from './types';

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
		expect(setMultiTag(tags, 't', 'b, a,, b').map(wireTag).slice(1, 3)).toEqual([
			{ name: 't', values: ['b'] },
			{ name: 't', values: ['a'] }
		]);
		expect(setMultiTag(tags, 't', '').some((t) => t.name === 't')).toBe(false);
		expect(setSingleTag([], 'image', 'u').map(wireTag)).toEqual([{ name: 'image', values: ['u'] }]);
	});

	it('keeps an override open while it is empty', () => {
		const tags = overrideTag([['t', 'x']].map(tagFromEvent), 'd', 'a');
		expect(overrideTag(tags, 'd', '').map(wireTag)).toEqual([
			{ name: 't', values: ['x'] },
			{ name: 'd', values: [''] }
		]);
	});

	it('gives a tag a field only when the field can hold all of it', () => {
		const field = (n: string) => OPTIONAL_TAGS[30040].find((o) => o.name === n)!;
		const fits = (n: string, ...rows: string[][]) => fieldFits(rows.map(tagFromEvent), field(n));
		expect(fits('author')).toBe(true);
		expect(fits('author', ['author', 'Smith, J.'])).toBe(true);
		expect(fits('author', ['author', 'A'], ['author', 'B'])).toBe(false);
		expect(fits('author', ['author', 'A', 'B'])).toBe(false);
		expect(fits('t', ['t', 'a'], ['t', 'b'])).toBe(true);
		expect(fits('t', ['t', 'a, b'])).toBe(false);
		expect(fits('summary', ['summary', 'a', 'b'])).toBe(true);
	});
});
