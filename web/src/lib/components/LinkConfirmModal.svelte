<script lang="ts">
	// "This link leaves tendrl" — the one renderer for $lib/link-gate. Catches
	// every click on an outward anchor at the document, so no link has to opt
	// in. Cancel, Esc and a click outside all return to the app.
	import { answerLink, askOpenLink, externalUrl, linkGate } from '$lib/link-gate.svelte';

	let openEl: HTMLButtonElement | undefined = $state();
	let back: HTMLElement | null = null;

	const host = $derived.by(() => {
		if (!linkGate.url) return '';
		const u = new URL(linkGate.url);
		return u.protocol === 'mailto:' ? 'your mail app' : u.host;
	});

	$effect(() => {
		if (!linkGate.url) return;
		back = document.activeElement as HTMLElement | null;
		openEl?.focus();
		return () => back?.focus?.({ preventScroll: true });
	});

	function onclick(e: MouseEvent) {
		const a = (e.target as Element | null)?.closest?.('a[href]') as HTMLAnchorElement | null;
		if (!a || a.hasAttribute('download') || !externalUrl(a.href, location.origin)) return;
		e.preventDefault();
		e.stopPropagation();
		askOpenLink(a.href);
	}

	// Keys belong to the dialog while it is up — an Esc must not also close
	// the menu under it, nor a letter run a reader command.
	function onkeydown(e: KeyboardEvent) {
		if (!linkGate.url) return;
		e.stopImmediatePropagation();
		if (e.key === 'Escape') {
			e.preventDefault();
			answerLink(false);
		}
	}
</script>

<svelte:document onclickcapture={onclick} />
<svelte:window onkeydowncapture={onkeydown} />

{#if linkGate.url}
	<!-- svelte-ignore a11y_click_events_have_key_events -->
	<div class="lc-backdrop" role="presentation" onclick={() => answerLink(false)}>
		<div
			class="lc-modal"
			role="dialog"
			aria-modal="true"
			aria-labelledby="lc-title"
			tabindex="-1"
			onclick={(e) => e.stopPropagation()}
		>
			<div class="lc-title" id="lc-title">This will take you to {host}</div>
			<div class="lc-url">{linkGate.url}</div>
			<div class="lc-actions">
				<button class="lc-btn" onclick={() => answerLink(false)}>Cancel</button>
				<button class="lc-btn lc-btn--primary" bind:this={openEl} onclick={() => answerLink(true)}>Open in browser ↗</button>
			</div>
		</div>
	</div>
{/if}

<style>
	.lc-backdrop {
		position: fixed;
		inset: 0;
		background: color-mix(in srgb, var(--bg, #000) 60%, transparent);
		display: flex;
		align-items: center;
		justify-content: center;
		z-index: 420; /* over every modal and preview a link can sit in */
	}
	.lc-modal {
		background: var(--bg-surface);
		border: 1px solid var(--panel-border);
		border-radius: var(--r-md);
		padding: 16px 18px;
		width: min(92vw, 460px);
		display: flex;
		flex-direction: column;
		gap: 10px;
	}
	.lc-title { font-weight: 600; overflow-wrap: anywhere; }
	.lc-url {
		font-family: var(--font-mono);
		font-size: var(--t-sm);
		color: var(--fg-muted);
		overflow-wrap: anywhere;
		max-height: 30vh;
		overflow-y: auto;
	}
	.lc-actions { display: flex; justify-content: flex-end; gap: 8px; margin-top: 4px; }
	.lc-btn {
		border: 1px solid var(--base3);
		background: transparent;
		color: var(--fg);
		cursor: pointer;
		padding: 5px 12px;
		border-radius: var(--r-md);
	}
	.lc-btn:hover { background: var(--bg-hover, color-mix(in srgb, var(--fg) 8%, transparent)); }
	.lc-btn--primary {
		border-color: color-mix(in srgb, var(--state-online) 60%, transparent);
		color: var(--state-online);
	}
</style>
