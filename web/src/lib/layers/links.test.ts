import { describe, expect, it } from 'vitest';
import { base as markdown } from './bases/markdown';
import { base as org } from './bases/org';
import { base as asciidoc } from './bases/asciidoc';
import { hostAllowed, linkTargets } from './links';

const targets = (b: { spans(t: string): any[] }, text: string) => linkTargets(text, b.spans(text));

describe('linkTargets', () => {
	it('markdown: link, image, bare url', () => {
		const t = 'See [docs](https://a.example/d) and ![pic](https://i.nostr.build/x.png) or https://b.example.';
		const got = targets(markdown, t);
		expect(got.map((g) => [g.href, g.image])).toEqual([
			['https://a.example/d', false],
			['https://i.nostr.build/x.png', true],
			['https://b.example', false]
		]);
		expect(targets(markdown, 'pic: https://i.nostr.build/q.jpg')[0].image).toBe(true);
		expect(t.slice(got[0].start, got[0].end)).toBe('[docs](https://a.example/d)');
	});

	it('org: described link, bare image link, non-web target', () => {
		const t = 'A [[https://a.example][docs]] then [[https://i.nostr.build/y.jpg]] and [[file:x.org][f]].';
		const got = targets(org, t);
		expect(got.map((g) => [g.href, g.image])).toEqual([
			['https://a.example', false],
			['https://i.nostr.build/y.jpg', true]
		]);
	});

	it('asciidoc: scheme macro keeps its scheme, link: and image macros', () => {
		const t = 'Go https://a.example/p[docs] or link:https://b.example[b].\n\nimage::https://i.nostr.build/z.webp[alt]\n';
		const got = targets(asciidoc, t);
		expect(got.map((g) => [g.href, g.image])).toEqual([
			['https://a.example/p', false],
			['https://b.example', false],
			['https://i.nostr.build/z.webp', true]
		]);
	});

	it('never links a non-web scheme', () => {
		expect(targets(markdown, '[x](javascript:alert(1))')).toEqual([]);
	});
});

describe('hostAllowed', () => {
	it('matches a host and its subdomains', () => {
		expect(hostAllowed('https://image.nostr.build/a.png', ['nostr.build'])).toBe(true);
		expect(hostAllowed('https://nostr.build/a.png', ['nostr.build'])).toBe(true);
		expect(hostAllowed('https://evilnostr.build/a.png', ['nostr.build'])).toBe(false);
		expect(hostAllowed('not a url', ['nostr.build'])).toBe(false);
	});
});
