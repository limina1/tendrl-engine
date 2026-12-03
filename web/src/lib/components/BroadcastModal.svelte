<script lang="ts">
	// Broadcast: re-send already-signed events — the one the picker was
	// opened on and everything connected to it (a publication's tree;
	// highlights, comments, annotations, narrations, …), listed by the engine
	// from the local store (`GET /broadcast/plan`). Tick events — all / none
	// act on what the filters show — pick relays, send. Nothing is signed.
	// The pick is the approval: the engine sends in any network mode, local
	// included, to exactly these relays. Opened via `app.broadcastModal` from
	// the event menu (b), the reader's tools sheet and the feed pill.
	// Delete mode is the same pick turned around: tick your own events and
	// relays, and the engine signs NIP-09 deletion requests for exactly
	// those and sends them to exactly those relays.
	import * as api from '$lib/api';
	import { getAppState } from '$lib/state.svelte';
	import { confirmState } from '$lib/network/fetch-events.svelte';
	import { broadcastDefaults } from '$lib/broadcast-defaults.svelte';

	const app = getAppState();
	const req = $derived(app.broadcastModal);

	let plan = $state<api.BroadcastPlan | null>(null);
	let loadErr = $state<string | null>(null);
	let picked = $state<Record<string, boolean>>({});
	let relayOn = $state<Record<string, boolean>>({});
	// Facets: a value maps to false when unchecked (absent = checked).
	let kindOff = $state<Record<string, boolean>>({});
	let authorOff = $state<Record<string, boolean>>({});
	let provOff = $state<Record<string, boolean>>({});
	let sending = $state(false);
	let result = $state<api.BroadcastSendResult | api.BroadcastDeleteResult | null>(null);
	let mode = $state<'broadcast' | 'delete'>('broadcast');
	/** The running send's operation id (client-minted) — the stop button. */
	let opId = $state<string | null>(null);
	let stopping = $state(false);
	async function stop() {
		if (!opId || stopping) return;
		stopping = true;
		try {
			await api.cancelPublish(opId);
		} catch (e) {
			stopping = false;
			sendErr = e instanceof Error ? e.message : String(e);
		}
	}
	let reason = $state('');
	const me = $derived(app.myPubkey);
	const deleting = $derived(mode === 'delete');
	// A bulk send (>50) asks again in PublishConfirmModal (z 250, below
	// us): stand down while it decides — the modal-yield rule.
	const yielding = $derived(sending && confirmState.intent?.type === 'publish_intent');
	/** Delete mode: only the author's own events can be retracted. */
	function selectable(r: api.BroadcastRow): boolean {
		return !deleting || (!!me && r.pubkey === me);
	}
	/** Broadcast starts with your default relays ticked (if you set any and
	 *  they're on offer); delete always starts with none. */
	function defaultRelayPick(m: 'broadcast' | 'delete', offered: string[]): Record<string, boolean> {
		const on: Record<string, boolean> = {};
		if (m === 'broadcast')
			for (const u of broadcastDefaults.relays) if (offered.includes(u)) on[u] = true;
		return on;
	}
	function setMode(m: 'broadcast' | 'delete') {
		if (m === mode || sending) return;
		mode = m;
		// A mode switch starts over: no event ticked, no stale result.
		picked = {};
		relayOn = defaultRelayPick(m, (plan?.relays ?? []).map((r) => r.url));
		result = null;
		sendErr = null;
	}
	let sendErr = $state<string | null>(null);

	const LOCAL = 'local only';

	$effect(() => {
		const root = req ? { coord: req.coord, id: req.id } : null;
		const openMode = req?.mode ?? 'broadcast';
		if (!root || (!root.coord && !root.id)) return;
		let live = true;
		api
			.getBroadcastPlan(root)
			.then((p) => {
				if (!live) return;
				plan = p;
				// Nothing starts ticked — no event, no relay. A send goes out only
				// with what the user picked here (an 800-event knowledge base once
				// went to every publish relay off the old pre-ticked defaults).
				picked = {};
				mode = openMode;
				relayOn = defaultRelayPick(openMode, p.relays.map((r) => r.url));
				result = null;
			})
			.catch((e) => {
				if (live) loadErr = e instanceof Error ? e.message : String(e);
			});
		return () => {
			live = false;
		};
	});

	function authorKey(r: api.BroadcastRow): string {
		return r.pubkey;
	}
	function authorName(pk: string): string {
		const r = plan?.rows.find((x) => x.pubkey === pk);
		return r?.author || `${pk.slice(0, 10)}…`;
	}
	function kindText(kind: number, name: string | null): string {
		return name ? `${kind} · ${name}` : String(kind);
	}

	type Facet = { key: string; label: string; n: number };
	function tally(keys: (r: api.BroadcastRow) => string[], label: (k: string) => string): Facet[] {
		const m = new Map<string, number>();
		for (const r of plan?.rows ?? []) for (const k of keys(r)) m.set(k, (m.get(k) ?? 0) + 1);
		return [...m.entries()]
			.map(([key, n]) => ({ key, label: label(key), n }))
			.sort((a, b) => b.n - a.n || a.label.localeCompare(b.label));
	}
	const kinds = $derived(
		tally(
			(r) => [String(r.kind)],
			(k) => {
				const r = plan?.rows.find((x) => String(x.kind) === k);
				return kindText(Number(k), r?.kind_name ?? null);
			}
		)
	);
	const authors = $derived(tally((r) => [authorKey(r)], authorName));
	const provenance = $derived(
		tally(
			(r) => (r.relays.length ? r.relays : [LOCAL]),
			(k) => k.replace(/^wss:\/\//, '')
		)
	);

	function visibleRow(r: api.BroadcastRow): boolean {
		if (kindOff[String(r.kind)]) return false;
		if (authorOff[authorKey(r)]) return false;
		const prov = r.relays.length ? r.relays : [LOCAL];
		return prov.some((p) => !provOff[p]);
	}
	const rows = $derived((plan?.rows ?? []).filter(visibleRow));
	const sendIds = $derived(rows.filter((r) => picked[r.id] && selectable(r)).map((r) => r.id));
	/** Relay chips: the publish / broadcast set; deleting adds every relay
	 *  your own events were seen on — where a retraction has to reach. */
	const relayChoices = $derived.by(() => {
		const base = plan?.relays ?? [];
		if (!deleting) return base;
		const have = new Set(base.map((r) => r.url));
		const extra = new Set<string>();
		for (const r of plan?.rows ?? [])
			if (selectable(r)) for (const u of r.relays) if (!have.has(u)) extra.add(u);
		return [
			...base,
			...[...extra].sort().map((url) => ({ url, publish: false, broadcast: false }))
		];
	});
	const hiddenPicked = $derived(
		(plan?.rows ?? []).filter((r) => picked[r.id] && !visibleRow(r)).length
	);
	const relays = $derived(relayChoices.filter((r) => relayOn[r.url]).map((r) => r.url));

	function setAll(on: boolean) {
		const next = { ...picked };
		for (const r of rows) if (selectable(r)) next[r.id] = on;
		picked = next;
	}
	function toggleFacet(
		map: Record<string, boolean>,
		key: string
	): Record<string, boolean> {
		return { ...map, [key]: !map[key] };
	}

	async function send() {
		if (sending || !sendIds.length || !relays.length) return;
		sending = true;
		sendErr = null;
		result = null;
		const client = crypto.randomUUID();
		opId = `op-client-${client}`;
		stopping = false;
		try {
			if (deleting) {
				const r = await api.deleteSelected(sendIds, relays, reason.trim() || undefined, client);
				result = r;
				const ok = r.relays.filter((x) => x.accepted === r.deletions).length;
				app.pushToast(
					`Deletion requests for ${r.targets} event(s) accepted by ${ok} of ${r.relays.length} relay(s)`,
					ok === r.relays.length ? 'success' : 'info',
					4500
				);
				picked = {};
			} else {
				const r = await api.broadcastSelected(sendIds, relays, client);
				result = r;
				app.pushToast(
					`Broadcast: ${r.landed} of ${r.events} event(s) landed`,
					r.landed === r.events ? 'success' : 'info',
					3500
				);
			}
			// Provenance changed — re-read so the relay column is current.
			if (req) plan = await api.getBroadcastPlan({ coord: req.coord, id: req.id });
		} catch (e) {
			sendErr = e instanceof Error ? e.message : String(e);
		} finally {
			sending = false;
			opId = null;
			stopping = false;
		}
	}

	function close() {
		if (sending) return;
		app.broadcastModal = null;
	}
	function onKey(e: KeyboardEvent) {
		if (e.key === 'Escape') close();
	}
	function when(ts: number): string {
		return new Date(ts * 1000).toLocaleDateString();
	}
</script>

<svelte:window onkeydown={onKey} />

{#if req}
	<div class="bk-backdrop" class:bk-backdrop--yield={yielding} onclick={close} role="presentation">
		<div
			class="bk-modal"
			onclick={(e) => e.stopPropagation()}
			role="dialog"
			aria-modal="true"
			aria-label="Broadcast"
			tabindex="-1"
		>
			<header class="bk-head">
				<span class="bk-modes" role="tablist" aria-label="Mode">
					<button
						role="tab"
						class="bk-mode-btn"
						class:bk-mode-btn--on={!deleting}
						aria-selected={!deleting}
						disabled={sending}
						onclick={() => setMode('broadcast')}>broadcast</button
					>
					<button
						role="tab"
						class="bk-mode-btn bk-mode-btn--del"
						class:bk-mode-btn--on={deleting}
						aria-selected={deleting}
						disabled={sending}
						onclick={() => setMode('delete')}>delete</button
					>
				</span>
				<span class="bk-doc" title={plan?.root ?? req.coord ?? req.id}>{req.title ?? plan?.title ?? req.coord ?? req.id}</span>
				<button class="bk-x" onclick={close} aria-label="Close" disabled={sending}>×</button>
			</header>

			{#if loadErr}
				<div class="bk-err">{loadErr}</div>
			{:else if !plan}
				<div class="bk-hint">gathering connected events…</div>
			{:else}
				{#if plan.local_mode}
					<div class="bk-note">
						Local mode — nothing reaches a relay except what you send from here, to the relays ticked
						below.
					</div>
				{/if}

				<div class="bk-sec">
					<span class="cap">to</span>
					{#each relayChoices as r (r.url)}
						<label
							class="bk-chip"
							title={r.publish ? 'publish relay' : r.broadcast ? 'broadcast relay' : 'your events were seen here'}
						>
							<input
								type="checkbox"
								checked={!!relayOn[r.url]}
								onchange={() => (relayOn = toggleFacet(relayOn, r.url))}
							/>
							{r.url.replace(/^wss:\/\//, '')}
						</label>
					{:else}
						<span class="bk-hint">no publish or broadcast relays configured — add one in the relays buffer</span>
					{/each}
					{#if !deleting && broadcastDefaults.relays.length}
						<span class="bk-hint">
							defaults pre-ticked
							<button class="bk-link" onclick={() => broadcastDefaults.clear()} title="Stop pre-ticking relays">clear</button>
						</span>
					{/if}
				</div>

				{#if deleting}
					<div class="bk-note bk-note--del">
						Sends a NIP-09 deletion request for each ticked event — only your own can be ticked.
						Relays that honour it drop the events; others may keep them, and copies elsewhere stay.
						<input
							class="bk-reason"
							placeholder="reason (optional, public)"
							bind:value={reason}
							disabled={sending}
						/>
					</div>
				{/if}

				<div class="bk-bar">
					<span>{sendIds.length} of {rows.length} shown selected</span>
					<button onclick={() => setAll(true)} disabled={!rows.length}>all</button>
					<button onclick={() => setAll(false)} disabled={!rows.length}>none</button>
					{#if rows.length < plan.rows.length}
						<span class="bk-hint">{plan.rows.length - rows.length} hidden by filters</span>
					{/if}
				</div>

				<ul class="bk-list">
					{#each rows as r (r.id)}
						<li class:bk-dim={r.deleted || !selectable(r)}>
							<label class="bk-row">
								<input
									type="checkbox"
									checked={!!picked[r.id] && selectable(r)}
									disabled={!selectable(r)}
									title={selectable(r) ? '' : 'not yours — only its author can delete it'}
									onchange={() => (picked = toggleFacet(picked, r.id))}
								/>
								<span class="bk-role bk-role--{r.role.replace(/\s/g, '-')}">{r.role}</span>
								<span class="bk-label" title={r.label}>{r.label || '(empty)'}</span>
								<span class="bk-by" title={r.pubkey}>{r.author ?? r.pubkey.slice(0, 8)}</span>
								<span class="bk-when">{when(r.created_at)}</span>
								<span
									class="bk-prov"
									class:bk-prov--local={!r.relays.length}
									title={r.relays.length ? r.relays.join('\n') : 'Only in your local store'}
									>{r.relays.length ? `${r.relays.length} relay${r.relays.length > 1 ? 's' : ''}` : 'local'}</span
								>
								{#if r.deleted}<span class="bk-del" title="You (its author) asked to delete it">deleted</span>{/if}
							</label>
						</li>
					{:else}
						<li class="bk-hint">nothing matches the filters</li>
					{/each}
				</ul>
				{#if plan.truncated}
					<div class="bk-hint">list capped at {plan.rows.length} events</div>
				{/if}

				<div class="bk-facets">
					{#each [{ cap: 'kind', items: kinds, map: 'kind' }, { cap: 'author', items: authors, map: 'author' }, { cap: 'provenance', items: provenance, map: 'prov' }] as g (g.cap)}
						<div class="bk-facet">
							<span class="cap">{g.cap}</span>
							{#each g.items as f (f.key)}
								{@const off = g.map === 'kind' ? kindOff[f.key] : g.map === 'author' ? authorOff[f.key] : provOff[f.key]}
								<label class="bk-chip" title={f.key}>
									<input
										type="checkbox"
										checked={!off}
										onchange={() => {
											if (g.map === 'kind') kindOff = toggleFacet(kindOff, f.key);
											else if (g.map === 'author') authorOff = toggleFacet(authorOff, f.key);
											else provOff = toggleFacet(provOff, f.key);
										}}
									/>
									{f.label} <span class="bk-n">{f.n}</span>
								</label>
							{/each}
						</div>
					{/each}
				</div>

				{#if result}
					<ul class="bk-result">
						{#each result.relays as r (r.relay)}
							<li class:bk-bad={r.rejected > 0}>
								{r.relay.replace(/^wss:\/\//, '')}: {r.accepted} accepted{#if r.rejected}, {r.rejected}
									rejected{#if r.message} — {r.message}{/if}{/if}
							</li>
						{/each}
					</ul>
				{/if}
				{#if sendErr}<div class="bk-err">{sendErr}</div>{/if}

				<div
					class="bk-target"
					class:bk-target--armed={sendIds.length > 0 && relays.length > 0}
					class:bk-target--del={deleting}
				>
					<div class="bk-count">
						{#if deleting}<span class="bk-verb">delete</span>{/if}
						<span class="bk-big">{sendIds.length}</span>
						event{sendIds.length === 1 ? '' : 's'}
						<span class="bk-arrow">→</span>
						<span class="bk-big">{relays.length}</span>
						relay{relays.length === 1 ? '' : 's'}
					</div>
					<div class="bk-dest">
						{#if relays.length}
							{relays.map((u) => u.replace(/^wss:\/\//, '')).join(' · ')}
						{:else}
							no relay ticked — nothing will be sent
						{/if}
					</div>
					<div class="bk-mode">
						network: {plan.local_mode ? 'local' : 'online'} — {deleting ? 'deletion requests are' : 'broadcast'}
						sent in every mode, local included
					</div>
				</div>

				<footer class="bk-foot">
					{#if hiddenPicked}
						<span class="bk-hint">{hiddenPicked} selected but hidden — not sent</span>
					{/if}
					<span class="sp"></span>
					{#if sending}
						<button
							class="bk-stop"
							onclick={stop}
							disabled={stopping}
							title="Stop sending — events a relay already took stay there">{stopping ? 'stopping…' : '■ stop'}</button
						>
					{/if}
					<button
						class="bk-go"
						class:bk-go--del={deleting}
						onclick={send}
						disabled={sending || !sendIds.length || !relays.length}
					>
						{sending
							? deleting
								? 'signing + sending…'
								: 'sending…'
							: `${deleting ? 'delete' : 'broadcast'} ${sendIds.length} event${sendIds.length === 1 ? '' : 's'} ${deleting ? 'on' : '→'} ${relays.length} relay${relays.length === 1 ? '' : 's'}`}
					</button>
				</footer>
			{/if}
		</div>
	</div>
{/if}

<style>
	.bk-backdrop {
		position: fixed;
		inset: 0;
		z-index: 300;
		background: rgba(0, 0, 0, 0.45);
		display: flex;
		align-items: flex-start;
		justify-content: center;
		padding-top: 6dvh;
	}
	.bk-backdrop--yield {
		visibility: hidden;
	}
	.bk-modal {
		width: min(820px, 96vw);
		max-height: 88dvh;
		background: var(--bg);
		border: 1px solid var(--panel-border-strong, var(--panel-border));
		border-radius: var(--r-sm, 3px);
		box-shadow: var(--shadow-lg, 0 8px 30px rgba(0, 0, 0, 0.4));
		padding: 12px;
		display: flex;
		flex-direction: column;
		gap: 8px;
		font-family: var(--font-mono);
		font-size: var(--t-xs);
		color: var(--fg);
		overflow: hidden;
	}
	.bk-head {
		display: flex;
		align-items: baseline;
		gap: 8px;
	}
	.bk-title {
		color: var(--blue);
		font-weight: 600;
	}
	.bk-doc {
		flex: 1;
		min-width: 0;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
		color: var(--base7);
	}
	.bk-x {
		background: none;
		border: none;
		color: var(--base6);
		font-size: 1.2em;
		cursor: pointer;
	}
	.cap {
		color: var(--base5);
		text-transform: uppercase;
		font-size: calc(var(--t-xs) - 1px);
		letter-spacing: 0.05em;
		margin-right: 4px;
	}
	.bk-note {
		padding: 6px 8px;
		border-left: 2px solid var(--state-local);
		background: var(--bg-surface);
		color: var(--base7);
	}
	.bk-sec,
	.bk-bar,
	.bk-facet,
	.bk-foot {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		gap: 6px;
	}
	.bk-bar button,
	.bk-go {
		font: inherit;
		padding: 2px 10px;
		border: 1px solid var(--panel-border);
		border-radius: var(--r-sm, 3px);
		background: var(--bg-surface);
		color: var(--fg);
		cursor: pointer;
	}
	.bk-go {
		border-color: var(--blue);
		color: var(--blue);
	}
	.bk-go:disabled,
	.bk-bar button:disabled {
		opacity: 0.5;
		cursor: default;
	}
	.bk-target {
		padding: 8px 10px;
		border: 1px solid var(--panel-border);
		border-left: 4px solid var(--state-local);
		border-radius: var(--r-sm, 3px);
		background: var(--bg-surface);
	}
	.bk-target--armed {
		border-color: var(--orange);
		border-left-color: var(--orange);
	}
	.bk-count {
		font-size: 1.15em;
	}
	.bk-big {
		font-size: 1.8em;
		font-weight: 700;
		line-height: 1;
	}
	.bk-target--armed .bk-big {
		color: var(--orange);
	}
	.bk-target--del.bk-target--armed {
		border-color: var(--red);
		border-left-color: var(--red);
	}
	.bk-target--del.bk-target--armed .bk-big,
	.bk-verb {
		color: var(--red);
	}
	.bk-verb {
		font-weight: 700;
		margin-right: 4px;
	}
	.bk-modes {
		display: inline-flex;
		border: 1px solid var(--panel-border);
		border-radius: var(--r-sm, 3px);
		overflow: hidden;
	}
	.bk-mode-btn {
		font: inherit;
		padding: 1px 10px;
		border: none;
		background: none;
		color: var(--base7);
		cursor: pointer;
	}
	.bk-mode-btn--on {
		background: var(--bg-surface);
		color: var(--blue);
		font-weight: 600;
	}
	.bk-mode-btn--del.bk-mode-btn--on {
		color: var(--red);
	}
	.bk-note--del {
		border-left-color: var(--red);
		display: flex;
		flex-wrap: wrap;
		gap: 6px;
		align-items: center;
	}
	.bk-reason {
		font: inherit;
		flex: 1;
		min-width: 200px;
		padding: 2px 6px;
		border: 1px solid var(--panel-border);
		border-radius: var(--r-sm, 3px);
		background: var(--bg);
		color: var(--fg);
	}
	.bk-link {
		font: inherit;
		border: none;
		background: none;
		padding: 0;
		color: var(--blue);
		text-decoration: underline;
		cursor: pointer;
	}
	.bk-stop {
		font: inherit;
		padding: 2px 10px;
		border: 1px solid var(--red);
		border-radius: var(--r-sm, 3px);
		background: var(--bg-surface);
		color: var(--red);
		cursor: pointer;
	}
	.bk-stop:disabled {
		opacity: 0.6;
		cursor: default;
	}
	.bk-go--del {
		border-color: var(--red);
		color: var(--red);
	}
	.bk-arrow {
		margin: 0 4px;
	}
	.bk-dest {
		margin-top: 4px;
		word-break: break-all;
	}
	.bk-mode {
		margin-top: 2px;
		color: var(--base7);
		font-size: 0.9em;
	}
	.bk-chip {
		display: inline-flex;
		align-items: center;
		gap: 4px;
		padding: 1px 6px;
		border: 1px solid var(--panel-border);
		border-radius: 10px;
		cursor: pointer;
		white-space: nowrap;
	}
	.bk-n {
		color: var(--base5);
	}
	.bk-list {
		list-style: none;
		margin: 0;
		padding: 0;
		overflow-y: auto;
		flex: 1;
		min-height: 120px;
		border: 1px solid var(--panel-border);
		border-radius: var(--r-sm, 3px);
	}
	.bk-list li {
		border-bottom: 1px solid var(--panel-border);
	}
	.bk-row {
		display: flex;
		align-items: center;
		gap: 8px;
		padding: 3px 6px;
		cursor: pointer;
	}
	.bk-row:hover {
		background: var(--bg-surface);
	}
	.bk-dim {
		opacity: 0.55;
	}
	.bk-role {
		flex-shrink: 0;
		min-width: 9ch;
		color: var(--base6);
	}
	.bk-role--index,
	.bk-role--section {
		color: var(--blue);
	}
	.bk-role--highlight {
		color: var(--yellow);
	}
	.bk-role--comment,
	.bk-role--reply {
		color: var(--green);
	}
	.bk-role--deletion {
		color: var(--red);
	}
	.bk-label {
		flex: 1;
		min-width: 0;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}
	.bk-by,
	.bk-when {
		color: var(--base5);
		white-space: nowrap;
		max-width: 14ch;
		overflow: hidden;
		text-overflow: ellipsis;
	}
	.bk-prov {
		color: var(--base6);
		white-space: nowrap;
	}
	.bk-prov--local {
		color: var(--state-local);
	}
	.bk-del {
		color: var(--red);
	}
	.bk-facets {
		display: flex;
		flex-direction: column;
		gap: 4px;
		max-height: 9rem;
		overflow-y: auto;
		flex-shrink: 0;
		border-top: 1px solid var(--panel-border);
		padding-top: 6px;
	}
	.bk-result {
		list-style: none;
		margin: 0;
		padding: 0;
		color: var(--green);
	}
	.bk-result .bk-bad {
		color: var(--yellow);
	}
	.bk-hint {
		color: var(--base5);
		font-style: italic;
	}
	.bk-err {
		color: var(--red);
	}
	.sp {
		flex: 1;
	}
	@media (max-width: 600px) {
		.bk-by,
		.bk-when {
			display: none;
		}
	}
</style>
