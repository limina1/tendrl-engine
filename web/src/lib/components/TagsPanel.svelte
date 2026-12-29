<script lang="ts">
	// The composer's tags panel: each tag is a name and a list of values,
	// emitted as `[name, values…]`. Tags the engine sets itself (d, title, m,
	// a, …) are listed read-only under the editable rows so the author sees
	// the whole tag set the event will carry. The ones the author may override
	// (`generated`: d, published_at) are fields showing the engine's value,
	// greyed until unlocked; an override is simply that tag in `tags`.
	import {
		fieldFits,
		overrideTag,
		setMultiTag,
		setSingleTag,
		type OptionalTag,
		type TagEntry
	} from '$lib/types';
	import type { GeneratedTag } from '$lib/api';

	let {
		tags,
		onupdate,
		auto = [],
		optional = [],
		generated = [],
		note = '',
		disabled = false,
		empty = 'No tags yet.'
	}: {
		tags: TagEntry[];
		onupdate: (tags: TagEntry[]) => void;
		/** Engine-set tags, shown read-only (`d · title · m text/markdown`). */
		auto?: string[];
		/** Tags the kind's spec names, each its own field; empty = not sent. */
		optional?: OptionalTag[];
		/** Tags the engine generates and the author may override. */
		generated?: GeneratedTag[];
		/** A consequence of the current identifier, under its field. */
		note?: string;
		disabled?: boolean;
		empty?: string;
	} = $props();

	const valuesOf = (t: TagEntry) => t.values ?? [t.value];

	const fields = $derived(optional.filter((o) => fieldFits(tags, o)));
	let moreOpen = $state(false);
	const has = (name: string) => tags.some((t) => t.name === name);
	const shown = $derived(fields.filter((o) => !o.more || moreOpen || has(o.name)));
	const folded = $derived(fields.length - shown.length);

	const own = (name: string) => tags.find((t) => t.name === name);
	function unlock(g: GeneratedTag) {
		if (disabled || !g.editable || own(g.name)) return;
		onupdate(overrideTag(tags, g.name, g.value ?? g.suggestion ?? ''));
	}
	const SOURCE: Record<GeneratedTag['source'], string> = {
		title: 'from the title',
		event: 'as published',
		draft: "this draft's",
		minted: 'generated when signed',
		declared: 'as published',
		first_version: 'your first version',
		now: 'when you sign'
	};
	/** Unix seconds ↔ the local `datetime-local` value. */
	const pad = (n: number) => String(n).padStart(2, '0');
	function toLocal(unix: string): string {
		const t = new Date(Number(unix) * 1000);
		if (!unix.trim() || Number.isNaN(t.getTime())) return '';
		return `${String(t.getFullYear()).padStart(4, '0')}-${pad(t.getMonth() + 1)}-${pad(t.getDate())}T${pad(t.getHours())}:${pad(t.getMinutes())}:${pad(t.getSeconds())}`;
	}
	function fromLocal(local: string): string {
		const ms = new Date(local).getTime();
		return Number.isNaN(ms) ? '' : String(Math.floor(ms / 1000));
	}
	const lockedText = (g: GeneratedTag) =>
		g.value === null
			? ''
			: g.name === 'published_at'
				? `${new Date(Number(g.value) * 1000).toLocaleString()} · ${g.value}`
				: g.value;

	// A tag with a field of its own is edited there, not in the rows.
	const rows = $derived(
		tags
			.map((tag, i) => ({ tag, i }))
			.filter(
				({ tag }) =>
					!fields.some((o) => o.name === tag.name) && !generated.some((g) => g.name === tag.name)
			)
	);
	const uid = $props.id();
	/** One string, whatever the event held: a summary an earlier version
	 *  split on its commas reads whole again. */
	const singleValue = (name: string) => {
		const t = tags.find((x) => x.name === name);
		return t ? valuesOf(t).join(', ') : '';
	};
	const listValue = (name: string) =>
		tags
			.filter((t) => t.name === name)
			.map((t) => t.value)
			.join(', ');

	function commit(i: number, name: string, values: string[]) {
		const next = tags.slice();
		next[i] = { name, value: values[0] ?? '', values };
		onupdate(next);
	}
	function setName(i: number, name: string) {
		commit(i, name.trim(), valuesOf(tags[i]));
	}
	function setValue(i: number, j: number, v: string) {
		const vs = valuesOf(tags[i]).slice();
		vs[j] = v;
		commit(i, tags[i].name, vs);
	}
	function addValue(i: number) {
		commit(i, tags[i].name, [...valuesOf(tags[i]), '']);
	}
	function removeValue(i: number, j: number) {
		const vs = valuesOf(tags[i]).filter((_, k) => k !== j);
		if (vs.length === 0) onupdate(tags.filter((_, k) => k !== i));
		else commit(i, tags[i].name, vs);
	}
	function addTag() {
		onupdate([...tags, { name: '', value: '', values: [''] }]);
	}
</script>

<div class="tags-panel">
	{#each generated as g (g.name)}
		{@const set = own(g.name)}
		<div class="tp-field">
			<label for="{uid}-{g.name}"
				>{g.name} <span class="tp-opt">{set ? 'yours' : SOURCE[g.source]}</span>
				{#if set}
					<button
						class="tp-lock"
						{disabled}
						title="Go back to the generated value"
						onclick={() => onupdate(tags.filter((t) => t.name !== g.name))}>use default</button
					>
				{:else if g.editable}
					<button class="tp-lock" {disabled} onclick={() => unlock(g)}>change</button>
				{/if}</label
			>
			{#if set && g.name === 'published_at'}
				<input
					id="{uid}-{g.name}"
					type="datetime-local"
					step="1"
					value={toLocal(set.value)}
					{disabled}
					onchange={(e) => onupdate(overrideTag(tags, g.name, fromLocal(e.currentTarget.value)))}
				/>
				<span class="tp-note">{set.value || 'empty — the default is used'}</span>
			{:else if set}
				<input
					id="{uid}-{g.name}"
					placeholder={g.suggestion ?? g.value ?? ''}
					value={set.value}
					{disabled}
					oninput={(e) => onupdate(overrideTag(tags, g.name, e.currentTarget.value))}
				/>
			{:else}
				<input
					id="{uid}-{g.name}"
					class="tp-locked"
					class:tp-fixed={!g.editable}
					readonly
					placeholder={SOURCE[g.source]}
					value={lockedText(g)}
					title={g.editable ? 'Click to change' : ''}
					onclick={() => unlock(g)}
				/>
			{/if}
			{#if g.name === 'd' && note}<span class="tp-note tp-note--warn">{note}</span>{/if}
		</div>
	{/each}
	{#each shown as o (o.name)}
		<div class="tp-field">
			<label for="{uid}-{o.name}">{o.name} <span class="tp-opt">optional</span></label>
			{#if o.multiline}
				<textarea
					id="{uid}-{o.name}"
					rows="3"
					placeholder={o.hint}
					value={singleValue(o.name)}
					{disabled}
					oninput={(e) => onupdate(setSingleTag(tags, o.name, e.currentTarget.value))}
				></textarea>
			{:else if o.multi}
				<input
					id="{uid}-{o.name}"
					placeholder={o.hint}
					value={listValue(o.name)}
					{disabled}
					onchange={(e) => onupdate(setMultiTag(tags, o.name, e.currentTarget.value))}
				/>
			{:else}
				{#if o.options}
					<datalist id="{uid}-{o.name}-options">
						{#each o.options as v (v)}<option value={v}></option>{/each}
					</datalist>
				{/if}
				<input
					id="{uid}-{o.name}"
					list={o.options ? `${uid}-${o.name}-options` : undefined}
					placeholder={o.hint}
					value={singleValue(o.name)}
					{disabled}
					oninput={(e) => onupdate(setSingleTag(tags, o.name, e.currentTarget.value))}
				/>
			{/if}
		</div>
	{/each}
	{#if folded > 0}
		<div><button class="tp-more" onclick={() => (moreOpen = true)}>more fields ({folded})</button></div>
	{/if}
	{#each rows as { tag, i } (i)}
		<div class="tp-row">
			<input
				class="tp-name"
				aria-label="Tag name"
				placeholder="name"
				value={tag.name}
				{disabled}
				onchange={(e) => setName(i, e.currentTarget.value)}
			/>
			{#each valuesOf(tag) as v, j (j)}
				<span class="tp-val">
					<input
						aria-label="Value {j + 1} of {tag.name || 'tag'}"
						placeholder="value"
						value={v}
						{disabled}
						oninput={(e) => setValue(i, j, e.currentTarget.value)}
					/>
					<button
						class="tp-x"
						aria-label="Remove value {j + 1}"
						title={valuesOf(tag).length === 1 ? 'Remove this tag' : 'Remove this value'}
						{disabled}
						onclick={() => removeValue(i, j)}>×</button
					>
				</span>
			{/each}
			<button class="tp-more" title="Add another value to this tag" {disabled} onclick={() => addValue(i)}
				>+ value</button
			>
		</div>
	{:else}
		{#if optional.length === 0}<div class="tp-empty">{empty}</div>{/if}
	{/each}
	<div class="tp-foot">
		<button class="tp-add" {disabled} onclick={addTag}>+ Tag</button>
	</div>
	{#if auto.length > 0}
		<div class="tp-auto" title="Set by the engine when it signs — not editable here">
			{#each auto as a (a)}<span>{a}</span>{/each}
		</div>
	{/if}
</div>

<style>
	.tags-panel {
		display: flex;
		flex-direction: column;
		gap: 2px;
		font-size: var(--t-sm);
	}
	.tp-row {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		gap: 4px;
		padding: 4px 0;
		border-bottom: 1px solid color-mix(in srgb, var(--border) 60%, transparent);
	}
	.tp-field {
		display: flex;
		flex-direction: column;
		gap: 3px;
		padding: 4px 0;
	}
	.tp-field label {
		font-family: var(--font-mono);
		font-size: var(--t-xs);
		color: var(--yellow, var(--fg));
	}
	.tp-opt,
	.tp-note {
		color: var(--fg-muted);
	}
	.tp-note {
		font-size: var(--t-xs);
	}
	.tp-note--warn {
		color: var(--orange, var(--yellow, var(--fg)));
	}
	.tp-lock {
		background: none;
		border: 0;
		padding: 0 4px;
		font: inherit;
		color: var(--fg-muted);
		text-decoration: underline;
		cursor: pointer;
	}
	.tp-lock:hover {
		color: var(--fg);
	}
	.tags-panel .tp-locked {
		color: var(--fg-muted);
		background: transparent;
		border-style: dashed;
		cursor: pointer;
	}
	.tags-panel .tp-fixed {
		cursor: default;
	}
	textarea {
		resize: vertical;
	}
	input,
	textarea {
		font-family: var(--font-mono);
		font-size: var(--t-xs);
		color: var(--fg);
		background: var(--bg-alt);
		border: 1px solid var(--border);
		border-radius: var(--r-sm);
		padding: 3px 6px;
		min-height: 26px;
		min-width: 0;
	}
	.tp-name {
		width: 72px;
		color: var(--yellow, var(--fg));
	}
	.tp-val {
		display: inline-flex;
		align-items: stretch;
		min-width: 0;
		flex: 1 1 110px;
	}
	.tp-val input {
		flex: 1;
		border-radius: var(--r-sm) 0 0 var(--r-sm);
	}
	.tp-x {
		background: var(--bg-alt);
		border: 1px solid var(--border);
		border-left: 0;
		border-radius: 0 var(--r-sm) var(--r-sm) 0;
		color: var(--fg-muted);
		cursor: pointer;
		min-width: 24px;
	}
	.tp-more,
	.tp-add {
		background: none;
		border: 1px dashed var(--border);
		border-radius: var(--r-sm);
		color: var(--fg-muted);
		cursor: pointer;
		font-size: var(--t-xs);
		padding: 2px 8px;
		min-height: 26px;
	}
	.tp-more:hover,
	.tp-add:hover,
	.tp-x:hover {
		color: var(--fg);
		border-color: var(--id-yours);
	}
	.tp-foot {
		padding-top: 6px;
	}
	.tp-empty {
		color: var(--fg-muted);
		font-size: var(--t-xs);
		padding: 4px 0;
	}
	.tp-auto {
		display: flex;
		flex-wrap: wrap;
		gap: 4px 10px;
		padding-top: 6px;
		font-family: var(--font-mono);
		font-size: var(--t-2xs);
		color: var(--fg-muted);
	}
</style>
