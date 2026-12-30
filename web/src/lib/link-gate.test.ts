import { describe, expect, it } from 'vitest';
import { externalUrl } from './link-gate.svelte';

describe('externalUrl', () => {
	const at = 'http://localhost:3030';
	it('asks about web and mail links', () => {
		expect(externalUrl('https://example.com/a?b#c', at)).toBe('https://example.com/a?b#c');
		expect(externalUrl('mailto:a@b.c', at)).toBe('mailto:a@b.c');
		expect(externalUrl('http://localhost:9999/x', at)).toBe('http://localhost:9999/x');
	});
	it('leaves the app’s own links and other schemes alone', () => {
		expect(externalUrl('/settings', at)).toBeNull();
		expect(externalUrl('#x', at)).toBeNull();
		expect(externalUrl('blob:http://localhost:3030/1', at)).toBeNull();
		expect(externalUrl('javascript:alert(1)', at)).toBeNull();
		expect(externalUrl('http://[bad', at)).toBeNull();
	});
});
