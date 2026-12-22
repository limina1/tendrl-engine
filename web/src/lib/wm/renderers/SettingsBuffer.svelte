<script module lang="ts">
	// Cross-instance throttle for the mount-load batch: caps the heavy
	// /settings, /ai/*, /embed and /identity loads to once/second across all
	// instances, so a remount can never storm those endpoints. Belt-and-braces
	// behind the real fix (idempotent BufferStore.openBuffer).
	let lastSettingsLoadAt = 0;
</script>

<script lang="ts">
	import { untrack } from 'svelte';
	import { getAppState } from '$lib/state.svelte';
	import { nip07, startNip07Watch } from '$lib/identity/nip07.svelte';
	import { promptText } from '$lib/wm/text-prompt.svelte';
	import {
		detectNip55,
		getSignerApps,
		fetchSignerPubkey,
		type Nip55SignerApp
	} from '$lib/identity/nip55';
	import { trigger as triggerTip, completeTip } from '$lib/wm/discovery.svelte';
	import { discovery, rearmDiscovery, rearmFeatureTours, setWalkthroughEnabled } from '$lib/wm/discovery.svelte';
	import * as api from '$lib/api';
	import { mediaPrefs } from '$lib/media-prefs.svelte';
	import { notifications as notifStore } from '$lib/notifications.svelte';
	// Settings › Notifications: the engine's rule rows; a change PUTs at once
	// (debounced) and the 🔔 store re-reads the list.
	let notifRules = $state<api.NotificationRule[]>([]);
	let notifErr = $state<string | null>(null);
	let notifTimer: ReturnType<typeof setTimeout> | null = null;
	let notifPending: Record<string, { on: boolean; how: 'count' | 'list' }> = {};
	$effect(() => {
		void (async () => {
			try {
				notifRules = await notifStore.reloadPrefs();
				notifErr = null;
			} catch (e) {
				notifErr = e instanceof Error ? e.message : String(e);
			}
		})();
	});
	function setNotif(key: string, entry: { on: boolean; how: 'count' | 'list' }) {
		notifRules = notifRules.map((r) => (r.key === key ? { ...r, ...entry } : r));
		notifPending[key] = entry;
		if (notifTimer) clearTimeout(notifTimer);
		notifTimer = setTimeout(() => {
			notifTimer = null;
			const batch = notifPending;
			notifPending = {};
			void notifStore.savePrefs(batch).then(
				(rules) => {
					notifRules = rules;
				},
				(e) => app.pushToast(`notifications: ${e instanceof Error ? e.message : String(e)}`, 'error')
			);
		}, 250);
	}

	// --- Media: image hosts (engine media.json), read once.
	$effect(() => {
		untrack(() => mediaPrefs.ensureLoaded());
	});
	async function updateMediaHosts(change: { add?: string[]; remove?: string[] }) {
		try {
			await mediaPrefs.update(change);
		} catch (e) {
			app.pushToast(api.errorMessage(e, "Couldn't update the image hosts"), 'error');
		}
	}
	async function addMediaHost() {
		const v = await promptText({
			title: 'Image host',
			placeholder: 'nostr.build',
			hint: 'A host (or any URL on it). Its subdomains are included.',
			confirmLabel: 'Add'
		});
		if (v) await updateMediaHosts({ add: [v] });
	}

	// --- Narration: the Blossom server set (upload target first, mirrors
	// after) — <data_dir>/blossom.json, engine-owned; the user's kind 10063
	// is offered as suggestions, never auto-adopted or auto-published.
	let narServers = $state<string[]>([]);
	let narSuggested = $state<string[]>([]);
	let narLoaded = $state(false);
	async function loadNarServers() {
		try {
			const r = await api.getNarrationServers();
			narServers = r.servers;
			narSuggested = r.suggested.filter((u) => !r.servers.includes(u));
		} catch {
			// Older engine without the route: block stays empty.
		} finally {
			narLoaded = true;
		}
	}
	async function saveNarServers(next: string[]) {
		try {
			const r = await api.setNarrationServers(next);
			narServers = r.servers;
			narSuggested = narSuggested.filter((u) => !r.servers.includes(u));
		} catch (e) {
			app.pushToast(e instanceof Error ? e.message : String(e), 'error');
		}
	}
	async function addNarServer(preset?: string) {
		const v =
			preset ??
			(await promptText({
				title: 'Blossom server',
				placeholder: 'blossom.band',
				hint: 'A BUD-01/02 server. The first in the list receives narration uploads; the others are mirror targets.',
				confirmLabel: 'Add'
			}));
		if (!v) return;
		await saveNarServers([...narServers, v]);
	}
	function removeNarServer(url: string) {
		void saveNarServers(narServers.filter((u) => u !== url));
	}
	function promoteNarServer(url: string) {
		void saveNarServers([url, ...narServers.filter((u) => u !== url)]);
	}
	$effect(() => {
		if (!narLoaded) void loadNarServers();
	});
	import { serviceRows } from '$lib/services';
	import { entryDrafts } from '$lib/wm/entry-drafts';
	import {
		atScaleMax,
		atScaleMin,
		resetTextScale,
		SCALE_DEFAULT,
		SCALE_STEP,
		stepTextScale,
		textScale,
		textScalePx
	} from '$lib/theme/text-scale.svelte';
	import ReadingControls from '$lib/components/ReadingControls.svelte';
	import { layers, setLayerEnabled, setUntaggedFormat, bindMimetype, bindPublication } from '$lib/layers/store.svelte';
	import { LAYERS, SOURCE_ID, CANONICAL_MIMETYPES, FORMAT_LABEL, basesFor, layerById } from '$lib/layers/registry';
	import { shell, type ShellPref, type MenuEdge } from '../shell.svelte';
	import type { Buffer } from '../types';
	import type { NetworkMode } from '$lib/types';
	import { commands, SCOPE_META, SCOPE_ORDER, BASE_KEYS } from '../commands';
	import { listLeaderBindings } from '../leader';
	import {
		commandPrefs,
		effectiveKeybinding,
		isCommandHidden,
		leaderOverrides,
		setHidden,
		setBinding,
		clearBinding,
		validateBinding
	} from '../command-prefs.svelte';
	import type {
		EditorInsertMode,
		SyncMode,
		ButtonLabels,
		ComposeDefaultMode,
		Inventory
	} from '$lib/types';
	import ThemePicker from '$lib/components/ThemePicker.svelte';

	let { buffer: _buffer }: { buffer: Buffer } = $props();

	// Appearance → Shell: force desktop/mobile rendering, or follow the
	// viewport. Same pref the tendrl-cycle-shell command steps through.
	const SHELL_PREFS: { id: ShellPref; label: string }[] = [
		{ id: 'auto', label: 'Auto' },
		{ id: 'desktop', label: 'Desktop' },
		{ id: 'mobile', label: 'Mobile' }
	];

	// Appearance → Menu edge: which side of the mobile bottom bar carries
	// the ☰ drawer button (handedness).
	const MENU_EDGES: { id: MenuEdge; label: string }[] = [
		{ id: 'left', label: 'Left' },
		{ id: 'right', label: 'Right' }
	];

	const app = getAppState();

	// Registries for the Commands / Keybindings sections, flattened from
	// the same sources the palette and leader popup run on — with the
	// user's custom-binding overrides applied, so the listing shows the
	// EFFECTIVE tree, not the defaults.
	const leaderBindings = $derived(listLeaderBindings(leaderOverrides(() => {})));

	// Keybinding capture: one row at a time flips into a readonly input
	// that records keystrokes (data-entry, so the shell's insert-mode
	// contract routes keys here). Enter saves, Esc/blur cancels,
	// Backspace pops a token, Space records the SPC leader prefix.
	let capture = $state<{ id: string; tokens: string[]; error: string | null } | null>(null);
	let captureEl: HTMLInputElement | null = $state(null);

	function startCapture(id: string) {
		capture = { id, tokens: [], error: null };
		setTimeout(() => captureEl?.focus(), 0);
	}

	function captureKeydown(e: KeyboardEvent) {
		if (!capture) return;
		e.preventDefault();
		e.stopPropagation();
		if (e.key === 'Escape') {
			capture = null;
			(e.currentTarget as HTMLElement).blur();
			return;
		}
		if (e.key === 'Enter') {
			if (capture.tokens.length > 0 && !capture.error) {
				setBinding(capture.id, capture.tokens.join(' '));
				capture = null;
				(e.currentTarget as HTMLElement).blur();
			}
			return;
		}
		if (e.key === 'Backspace') capture.tokens.pop();
		else if (e.key === ' ') capture.tokens.push('SPC');
		else if (e.key.length === 1) capture.tokens.push(e.key);
		else return; // modifiers etc. — ignore
		capture.error = capture.tokens.length > 0 ? validateBinding(capture.tokens, capture.id) : null;
	}

	// Snapshot of the last-saved values from config.toml. Loaded on
	// mount + after a successful save. Compared against the live
	// app.* values to drive the dirty flag on the Save button.
	type SavedBaseline = {
		editor: { line_numbers: boolean; vim_mode: boolean; insert_mode: string };
		compose: { default_mode: string; sync_mode: string; button_labels: string };
		network: { mode: string };
		identity_source: string | null;
		identity_lock_timeout_minutes: number;
	};
	let savedBaseline = $state<SavedBaseline | null>(null);

	async function captureSavedBaseline() {
		try {
			const s = await api.getSettings();
			savedBaseline = {
				editor: s.editor,
				compose: s.compose,
				network: s.network,
				identity_source: s.identity?.source ?? null,
				identity_lock_timeout_minutes: s.identity?.lock_timeout_minutes ?? 0
			};
		} catch {
			// Endpoint unavailable — leave baseline null, dirty stays
			// false (button disabled) so we don't false-claim changes.
			savedBaseline = null;
		}
	}

	// --- AI assistant settings (provider/model/auth + tool policy) ---
	let aiSettings = $state<api.AiSettings | null>(null);
	let aiBusy = $state(false);

	async function loadAiSettings() {
		try {
			aiSettings = await api.getAiSettings();
		} catch {
			aiSettings = null;
		}
	}

	// --- Editable system prompt (prompt.md) ---
	let aiPrompt = $state('');
	let aiPromptPath = $state('');
	let aiPromptDirty = $state(false);
	// An edited-but-unsaved prompt survives a buffer switch: parked on
	// teardown while dirty, re-applied over the engine's copy on reload.
	const AI_PROMPT_DRAFT = 'settings:ai-prompt';
	$effect(() => {
		return () => entryDrafts.set(AI_PROMPT_DRAFT, aiPromptDirty ? aiPrompt : '');
	});

	async function loadAiPrompt() {
		try {
			const r = await api.getAiPrompt();
			aiPrompt = r.content;
			aiPromptPath = r.path;
			aiPromptDirty = false;
			const draft = entryDrafts.get(AI_PROMPT_DRAFT);
			if (draft && draft !== r.content) {
				aiPrompt = draft;
				aiPromptDirty = true;
			}
		} catch {
			/* leave blank if unavailable */
		}
	}

	async function saveAiPrompt() {
		aiBusy = true;
		try {
			await api.saveAiPrompt(aiPrompt);
			aiPromptDirty = false;
			entryDrafts.clear(AI_PROMPT_DRAFT);
			app.pushToast('System prompt saved', 'success', 2500);
		} catch (e) {
			app.pushToast(
				`Prompt save failed: ${e instanceof Error ? e.message : String(e)}`,
				'error',
				4000
			);
		} finally {
			aiBusy = false;
		}
	}

	async function applyAiUpdate(update: api.AiSettingsUpdate) {
		aiBusy = true;
		try {
			aiSettings = await api.saveAiSettings(update);
		} catch (e) {
			app.pushToast(
				`AI settings save failed: ${e instanceof Error ? e.message : String(e)}`,
				'error',
				4000
			);
		} finally {
			aiBusy = false;
		}
	}

	// MCP: the same catalog over /mcp for an external harness. Loaded with
	// the AI settings; the copy button hands over the `claude mcp add` line.
	let mcpInfo = $state<api.McpInfo | null>(null);
	async function loadMcpInfo() {
		try {
			mcpInfo = await api.getMcpInfo();
		} catch {
			mcpInfo = null; // [mcp] enabled = false, or an older engine
		}
	}
	async function copyMcpAdd() {
		if (!mcpInfo) return;
		try {
			await navigator.clipboard.writeText(mcpInfo.claude_mcp_add);
			app.pushToast('Copied the claude mcp add command', 'success');
		} catch {
			app.pushToast('Clipboard unavailable — the command is shown below', 'error', 4000);
		}
	}

	function toggleAiTool(name: string, enabled: boolean) {
		if (!aiSettings) return;
		const names = aiSettings.tools
			.filter((t) => (t.name === name ? enabled : t.enabled))
			.map((t) => t.name);
		applyAiUpdate({ enabled_tools: names });
	}

	// Mount-once setup. Wrapped in `untrack` because the body reads reactive
	// state synchronously (triggerTip reads the discovery queue; the loaders'
	// async writes land in aiSettings/identity/embedding/baseline) — without it,
	// every load's write re-runs the effect and re-fires every fetch, a cascade
	// that storms /identity, /ai/settings, /ai/prompt, /embed/status and
	// /settings until the browser refuses new connections (ERR_INSUFFICIENT_
	// RESOURCES). untrack makes it run exactly once when the buffer mounts.
	$effect(() => {
		untrack(() => {
			// Safety net: coalesce the batch to once/second across instances. The
			// real fix for the old remount storm is `BufferStore.openBuffer` being
			// idempotent (re-opening the focused buffer is a no-op); this stays as
			// cheap insurance so a future remount regression can't storm the engine.
			const now = Date.now();
			if (now - lastSettingsLoadAt < 1000) return;
			lastSettingsLoadAt = now;
			// Keep window.nostr detection live: the watcher bursts now (covers the
			// document_start inject race) and re-checks on return-to-tab via its own
			// listeners, so enabling/unlocking the extension *after* Settings is
			// open lights up the radio on its own — no effect re-run needed.
			startNip07Watch();
			// NIP-55 signer apps exist only inside the Android host; off it
			// this stays [] and the signer-app block never renders.
			if (detectNip55()) {
				getSignerApps()
					.then((apps) => (signerApps = apps))
					.catch((e) => {
						console.warn('[nip55] signer app enumeration failed:', e);
						signerApps = [];
					});
			}
			// Walkthrough: opening Settings is what the `sign-in` card asked for —
			// complete it — and the "ways in" beat of the first-run walk fires
			// here. Precondition-gated (`relevantWhen: !hasIdentity`), so it
			// self-suppresses for anyone already signed in; seen-gating stops it
			// re-nagging. Also this buffer's opt-in registry `tour`.
			completeTip('sign-in');
			triggerTip('sign-in-methods');
			// Force a fresh /identity + /settings fetch on mount so a recent engine
			// restart doesn't leave stale status from the last 30s-poll tick.
			app.refreshIdentity();
			captureSavedBaseline();
			loadAiSettings();
			void loadMcpInfo();
			loadAiPrompt();
			// Fresh embedding status so the Embeddings section reflects live health
			// + index counts, not the last 30s-poll tick.
			app.refreshEmbeddingStatus();
		});
	});

	// Inputs for engine login flow
	let ncryptsecInput = $state('');
	let passwordInput = $state('');
	// Watch-only (npub) login — the lightest way in, listed first: on a
	// phone there's no NIP-07 extension and pasting an ncryptsec is heavy.
	// svelte-ignore state_referenced_locally
	let npubInput = $state(entryDrafts.get('settings:npub'));
	$effect(() => {
		return () => entryDrafts.set('settings:npub', npubInput);
	});

	async function doNpubLogin() {
		const v = npubInput.trim();
		if (!v) return;
		await app.handleIdentityNpubLogin(v);
		npubInput = '';
		entryDrafts.clear('settings:npub');
	}

	// NIP-55 signer apps (Amber) — Android host only. Enumerated in the
	// mount-load batch above; connecting routes through the same external-
	// signer machinery as NIP-07.
	let signerApps = $state<Nip55SignerApp[]>([]);
	let signerConnecting = $state<string | null>(null);
	// Watch-only upgrade gate: same pubkey displaces the watch seamlessly;
	// a different pubkey pauses here for an explicit confirm (no silent
	// feed-scope swap, and no browser dialogs — inline confirm per the UI
	// pattern catalog).
	let pendingSignerSwitch = $state<{ app: Nip55SignerApp; pubkey: string } | null>(null);

	async function connectSignerApp(signerApp: Nip55SignerApp) {
		pendingSignerSwitch = null;
		signerConnecting = signerApp.packageName;
		try {
			const watching =
				app.identityStatus?.state === 'watching' ? app.identityStatus?.pubkey : null;
			if (watching) {
				// Fetch the signer's pubkey first (one consent intent) so we can
				// compare before displacing the watched identity. Passing it as
				// the prefetched pubkey means no second prompt on connect.
				const pubkey = await fetchSignerPubkey(signerApp.packageName);
				if (pubkey !== watching) {
					pendingSignerSwitch = { app: signerApp, pubkey };
					return;
				}
				await app.handleSelectNip55Source(signerApp.packageName, pubkey);
			} else {
				await app.handleSelectNip55Source(signerApp.packageName);
			}
		} catch (e) {
			console.warn('[nip55] connect failed:', e);
		} finally {
			signerConnecting = null;
		}
	}

	async function confirmSignerSwitch() {
		const pending = pendingSignerSwitch;
		pendingSignerSwitch = null;
		if (pending) {
			await app.handleSelectNip55Source(pending.app.packageName, pending.pubkey);
		}
	}
	// Inputs for the assistant identity flow
	let assistantKeyInput = $state('');
	let assistantPasswordInput = $state('');
	const assistantState = $derived(app.assistantStatus?.state ?? 'none');

	async function doAssistantLogin() {
		const v = assistantKeyInput.trim();
		if (!v) return;
		await app.handleAssistantLogin(v);
		assistantKeyInput = '';
	}

	async function doAssistantUnlock() {
		const v = assistantPasswordInput;
		if (!v) return;
		await app.handleAssistantUnlock(v);
		assistantPasswordInput = '';
	}

	// Prefer the live session source. Fall back to the source the user
	// last persisted (config.toml [identity] source) so a fresh reload
	// doesn't flash "engine" for the ~1–2s before the NIP-07
	// auto-reconnect completes. Final fallback: 'engine'.
	const currentSource = $derived(
		app.identityStatus?.source ?? app.savedIdentitySource ?? 'engine'
	);
	const currentState = $derived(app.identityStatus?.state ?? 'none');
	const isAutoReconnecting = $derived(app.identityAutoReconnecting);

	async function pickSource(source: 'engine' | 'nip07' | 'nip46') {
		if (source === 'engine') {
			await app.handleSelectEngineSource();
		} else if (source === 'nip07') {
			await app.handleSelectNip07Source();
		} else if (source === 'nip46') {
			const uri = await promptText({
				title: 'Connect a bunker (NIP-46)',
				placeholder: 'bunker://<pubkey>?relay=wss://…&secret=…',
				hint: 'Paste the URI your remote signer gave you (nsecbunker, Amber, nak bunker). The engine keeps the pairing in the OS keyring.',
				confirmLabel: 'Connect'
			});
			if (uri && uri.trim()) await app.handleSelectBunkerSource(uri);
		}
	}
	const bunker = $derived(app.bunkerStatus);
	const assistantBunker = $derived(app.assistantBunkerStatus);
	const assistantSource = $derived(app.assistantStatus?.source ?? 'engine');

	async function connectAssistantBunker() {
		const uri = await promptText({
			title: 'Connect a bunker for the assistant (NIP-46)',
			placeholder: 'bunker://<pubkey>?relay=wss://…&secret=…',
			hint: 'The agent signs with this account — e.g. a second Amber account, or an nsecbunker key. Never your main key.',
			confirmLabel: 'Connect'
		});
		if (uri && uri.trim()) await app.handleAssistantBunkerConnect(uri);
	}

	async function doLogin() {
		const v = ncryptsecInput.trim();
		if (!v) return;
		await app.handleIdentityLogin(v);
		ncryptsecInput = '';
	}

	async function doUnlock() {
		const v = passwordInput;
		if (!v) return;
		await app.handleIdentityUnlock(v);
		passwordInput = '';
	}

	const networkMode = $derived(app.networkStatus?.mode ?? 'confirm');
	async function setNetworkMode(mode: NetworkMode) {
		if (networkMode === mode) return;
		await app.handleSetNetworkMode(mode);
	}

	let saving = $state(false);

	/** True when any live setting differs from the last-saved value in
	 *  config.toml. Drives the dirty visual + enabled state on the
	 *  Save Settings button — nothing to save means nothing to click.
	 *
	 *  Default-dirty when the baseline hasn't loaded yet: better to
	 *  let the user click (no-op save) than to stick the button in a
	 *  perma-disabled state if `/api/v1/settings` errored or hasn't
	 *  resolved yet. */
	const settingsDirty = $derived.by(() => {
		const b = savedBaseline;
		if (!b) return true;
		if (b.editor.line_numbers !== app.editorLineNumbers) return true;
		if (b.editor.vim_mode !== app.editorVimMode) return true;
		if (b.editor.insert_mode !== app.editorInsertMode) return true;
		if (b.compose.default_mode !== app.composeDefaultMode) return true;
		if (b.compose.sync_mode !== app.syncMode) return true;
		if (b.compose.button_labels !== app.buttonLabels) return true;
		// networkStatus may briefly be null before the first poll —
		// don't false-positive in that window. Only call it dirty
		// when we actually have a live mode to compare against.
		const liveMode = app.networkStatus?.mode;
		if (liveMode != null && b.network.mode !== liveMode) return true;
		const liveSource = app.identityStatus?.source ?? 'engine';
		if ((b.identity_source ?? 'engine') !== liveSource) return true;
		// Live timeout is applied immediately via the lock-timeout
		// endpoint; dirty just means it isn't persisted to config yet.
		if (b.identity_lock_timeout_minutes !== (app.identityStatus?.lock_timeout_minutes ?? 0))
			return true;
		return false;
	});

	// Local-DB inventory. The engine computes it with a full note-table
	// scan, so it loads lazily on first open of the section (and is served
	// from a 60s engine-side cache thereafter) rather than on every
	// Settings mount. Refresh forces a rescan.
	let inventory = $state<Inventory | null>(null);
	let inventoryLoading = $state(false);
	let inventoryError = $state<string | null>(null);
	// Both histograms have long tails — show a head, expand on demand.
	let showAllKinds = $state(false);
	let showAllAuthors = $state(false);
	const KIND_HEAD = 12;
	const AUTHOR_HEAD = 10;

	async function loadInventory(refresh = false) {
		inventoryLoading = true;
		inventoryError = null;
		try {
			inventory = await api.getInventory({ refresh });
		} catch (e) {
			inventoryError = api.errorMessage(e, 'Could not read the local database');
		} finally {
			inventoryLoading = false;
		}
	}

	function onInventoryToggle(e: Event) {
		const open = (e.currentTarget as HTMLDetailsElement).open;
		if (open && !inventory && !inventoryLoading) void loadInventory();
	}

	const visibleKinds = $derived(
		showAllKinds ? (inventory?.kinds ?? []) : (inventory?.kinds ?? []).slice(0, KIND_HEAD)
	);
	const visibleAuthors = $derived(
		showAllAuthors ? (inventory?.authors ?? []) : (inventory?.authors ?? []).slice(0, AUTHOR_HEAD)
	);
	// Bars are proportional to the largest bucket in each histogram, not to
	// the total — a 60%-of-everything kind would otherwise flatten the rest
	// into invisibility.
	const maxKindCount = $derived(Math.max(1, ...(inventory?.kinds ?? []).map((k) => k.count)));
	const maxAuthorCount = $derived(Math.max(1, ...(inventory?.authors ?? []).map((a) => a.count)));
	const maxRelayCount = $derived(Math.max(1, ...(inventory?.relays ?? []).map((r) => r.count)));

	function formatCount(n: number): string {
		return n.toLocaleString();
	}

	function formatBytes(bytes: number): string {
		if (bytes <= 0) return '0 B';
		const units = ['B', 'KB', 'MB', 'GB', 'TB'];
		const i = Math.min(units.length - 1, Math.floor(Math.log(bytes) / Math.log(1024)));
		const value = bytes / 1024 ** i;
		return `${value >= 100 || i === 0 ? Math.round(value) : value.toFixed(1)} ${units[i]}`;
	}

	// Two-step armed delete for the embedding index / model (no browser
	// confirm — feat-ui-patterns): first click arms, second runs, 4s disarms.
	let embedDeleteArmed = $state<'index' | 'model' | null>(null);
	let embedDeleteTimer: ReturnType<typeof setTimeout> | null = null;
	function armEmbedDelete(what: 'index' | 'model') {
		if (embedDeleteTimer) clearTimeout(embedDeleteTimer);
		if (embedDeleteArmed !== what) {
			embedDeleteArmed = what;
			embedDeleteTimer = setTimeout(() => (embedDeleteArmed = null), 4000);
			return;
		}
		embedDeleteArmed = null;
		app.handleDeleteEmbedding(what);
	}

	function formatDay(ts: number | undefined): string {
		if (!ts) return '—';
		return new Date(ts * 1000).toLocaleDateString();
	}

	function snapshotAge(ts: number): string {
		const secs = Math.max(0, Math.floor(Date.now() / 1000) - ts);
		if (secs < 5) return 'just now';
		if (secs < 60) return `${secs}s ago`;
		if (secs < 3600) return `${Math.floor(secs / 60)}m ago`;
		return `${Math.floor(secs / 3600)}h ago`;
	}

	// Purge button state. Calls the engine's /api/v1/purge which
	// deletes the LMDB files + re-execs itself in-place; the toast
	// driven by handlePurge tracks the ~1 second reconnect window.
	let purgeLoading = $state(false);
	async function requestPurge() {
		// Resolve data_dir live right before the confirm. Reading from
		// app.dataDir (populated during initialize()) was unreliable
		// when the buffer was opened before init finished, or when the
		// dataDir state field hadn't been hot-reloaded yet. A direct
		// fetch here is sub-10ms and guarantees the prompt always
		// names the actual path the engine will unlink.
		let path = '<unknown — engine config not reachable>';
		try {
			const cfg = await api.getConfig();
			if (cfg.data_dir) path = cfg.data_dir;
		} catch {
			/* fall back to the unknown placeholder */
		}
		const msg =
			'Purge the local nostrdb cache and restart the engine?\n\n' +
			`Files to delete:\n  ${path}/data.mdb\n  ${path}/lock.mdb\n\n` +
			'Preserved: relays.json (in same dir), config.toml, identity ncryptsec.';
		if (!confirm(msg)) return;
		purgeLoading = true;
		try {
			await app.handlePurge();
		} finally {
			purgeLoading = false;
		}
	}

	async function saveSettings() {
		saving = true;
		try {
			const sourceToPersist = app.identityStatus?.source ?? 'engine';
			const resp = await api.snapshotConfig({
				include_relays: true,
				editor: {
					line_numbers: app.editorLineNumbers,
					vim_mode: app.editorVimMode,
					insert_mode: app.editorInsertMode
				},
				compose: {
					default_mode: app.composeDefaultMode,
					sync_mode: app.syncMode,
					button_labels: app.buttonLabels
				},
				network_mode: app.networkStatus?.mode ?? 'confirm',
				// Persist the current signing source so reload reconnects
				// to the same extension/key without manual re-select.
				identity_source: sourceToPersist,
				// Persist the live auto-lock timeout (0 = never) so it
				// survives a restart, matching the live session value.
				identity_lock_timeout_minutes: app.identityStatus?.lock_timeout_minutes ?? 0
			});
			// Mirror the just-persisted value into the in-memory cache
			// so `currentSource`'s fallback chain reflects the user's
			// latest choice immediately — important if they don't reload
			// right away but later look at the radio.
			app.setSavedIdentitySource(sourceToPersist);
			app.pushToast(resp.message, 'success', 3500);
			// Re-capture baseline so the dirty flag clears.
			await captureSavedBaseline();
		} catch (e) {
			app.pushToast(
				`Save failed: ${e instanceof Error ? e.message : String(e)}`,
				'error',
				5000
			);
		} finally {
			saving = false;
		}
	}
</script>

<div class="settings-view">
	<div class="settings-header">
		<span class="settings-header-title">Settings</span>
		<button
			class="settings-save"
			class:settings-save--dirty={settingsDirty}
			onclick={saveSettings}
			disabled={saving}
			title={!settingsDirty
				? 'Current settings already match config.toml — click to re-write them anyway and confirm.'
				: 'Write current identity source · editor · compose · network · relays into config.toml so the next boot starts here.'}
		>
			{saving ? 'Saving…' : settingsDirty ? 'Save settings *' : 'Save settings'}
		</button>
	</div>

	<details class="settings-group">
		<summary class="settings-group-title">Engine</summary>
		<div class="settings-group-body">

		<div class="settings-row">
			<span class="settings-label">Version</span>
			<div class="status-row">
				{#if app.engineVersion}
					<span class="pill pill--ghost source-pill">v{app.engineVersion}</span>
					<span class="pill pill--online">ok</span>
				{:else}
					<span class="pill pill--ghost source-pill">connecting…</span>
				{/if}
			</div>
		</div>
		</div>
	</details>

	<details class="settings-group" open>
		<summary class="settings-group-title">Appearance</summary>
		<div class="settings-group-body">

		<div class="appearance-controls">
			<div class="appearance-field">
				<label
					class="appearance-field__label"
					for="high-contrast"
					title="Boosts text and borders over the current theme for readability. Defaults to your OS “increase contrast” setting."
				>High contrast</label>
				<label class="switch">
					<input
						id="high-contrast"
						type="checkbox"
						checked={app.highContrast}
						onchange={(e) => app.setHighContrast(e.currentTarget.checked)}
					/>
					<span class="switch-text">{app.highContrast ? 'on' : 'off'}</span>
				</label>
			</div>

			<div class="appearance-field">
				<label
					class="appearance-field__label"
					for="theme-preview"
					title="When on, hovering a theme in the picker re-skins the app live so you can preview before choosing. Off by default — the sweep of colors can be jarring."
				>Live preview</label>
				<label class="switch">
					<input
						id="theme-preview"
						type="checkbox"
						checked={app.themePreview}
						onchange={(e) => app.setThemePreview(e.currentTarget.checked)}
					/>
					<span class="switch-text">{app.themePreview ? 'on' : 'off'}</span>
				</label>
			</div>

			<div class="appearance-field">
				<span
					class="appearance-field__label"
					title="Color scheme for the whole interface. Click a theme to keep it (turn on Live preview to preview on hover). The sun/moon button in the header toggles dark ⇄ light; your choice is remembered on this device."
				>Theme</span>
				<ThemePicker
					current={app.currentTheme}
					livePreview={app.themePreview}
					oncommit={(id) => app.setTheme(id)}
				/>
			</div>
		</div>

		<div class="settings-row">
			<span
				class="settings-label"
				title="Scales the whole interface — type, spacing and chrome together."
			>Text size</span>
			<!-- A stepper, not a preset ladder: "Large" means something different
			     on a phone, a laptop and a 4K panel, so each device steps to where
			     it wants instead of picking from four fixed rungs. -->
			<span class="stepper">
				<button
					onclick={() => stepTextScale(-1)}
					disabled={atScaleMin()}
					aria-label="Smaller interface text">−</button>
				<span class="stepper__val">{textScalePx()}px</span>
				<button
					onclick={() => stepTextScale(1)}
					disabled={atScaleMax()}
					aria-label="Larger interface text">+</button>
			</span>
			<span class="stepper__pct">{Math.round(textScale.factor * 100)}%</span>
			<button
				class="stepper__reset"
				onclick={resetTextScale}
				disabled={Math.abs(textScale.factor - SCALE_DEFAULT) < 1e-6}
				title="Back to the shipped size"
			>reset</button>
		</div>
		<p class="settings-hint">
			Scales the whole interface in {Math.round(SCALE_STEP * 100)}% steps. Applies
			instantly and is saved on this device — it isn't part of the engine config and
			doesn't sync across machines.
		</p>

		<div class="settings-row settings-row--wrap">
			<span
				class="settings-label"
				title="Typography for document bodies — the reader, the pager and single-document buffers."
			>Reading</span>
			<ReadingControls />
		</div>
		<p class="settings-hint">
			Sections are stored as plain text, so the reader is styled by typography
			rather than markup: a measured column (line length in characters), a
			reading face, and independent size and line spacing. The same controls sit
			behind <code>Aa</code> in the reader's toolbar, where you can judge them
			against the text. Saved on this device.
		</p>


		<div class="settings-row">
			<span
				class="settings-label"
				title="Desktop = window-manager shell (class slots, splits, leader key). Mobile = bottom-bar shell (class panels, work rail). Auto follows the viewport width."
			>Shell</span>
			<div class="radio-group">
				{#each SHELL_PREFS as p (p.id)}
					<label class="radio">
						<input
							type="radio"
							name="shell-pref"
							value={p.id}
							checked={shell.pref === p.id}
							onchange={() => shell.setPref(p.id)}
						/>
						<span>{p.label}</span>
					</label>
				{/each}
			</div>
		</div>
		<p class="settings-hint">
			Forces the desktop WM or the mobile bottom-bar shell regardless of screen
			size; Auto follows the viewport (now rendering: {shell.mode}). Applies
			instantly, saved on this device. Also steppable via the
			<code>tendrl-cycle-shell</code> command.
		</p>

		<div class="settings-row">
			<span
				class="settings-label"
				title="Which edge of the mobile bottom bar carries the ☰ buffer/status drawer button"
			>Menu edge</span>
			<div class="radio-group">
				{#each MENU_EDGES as m (m.id)}
					<label class="radio">
						<input
							type="radio"
							name="menu-edge"
							value={m.id}
							checked={shell.menuEdge === m.id}
							onchange={() => shell.setMenuEdge(m.id)}
						/>
						<span>{m.label}</span>
					</label>
				{/each}
			</div>
		</div>
		<p class="settings-hint">
			Puts the mobile bar's ☰ menu on the left or right edge (handedness).
			Mobile shell only; applies instantly, saved on this device.
		</p>
		</div>
	</details>

	<details class="settings-group">
		<summary class="settings-group-title">Layers</summary>
		<div class="settings-group-body">
		<p class="settings-hint">
			Markup layers are on by default. A section renders with the layer its
			<code>m</code> tag names (or its book's, or the one its kind fixes by
			spec — NIP-23 articles are Markdown, NIP-54 wiki pages AsciiDoc); switch
			any off here. The reader's <code>T</code> → markup row picks per buffer
			and can remember the choice. A layer only styles the stored text in place
			— nothing is rewritten, so highlights and references keep their offsets.
			Saved on this device.
		</p>
		{#each LAYERS as l (l.id)}
			<div class="settings-row">
				<span class="settings-label" title="for {l.mimetypes.join(', ')}">{l.label}</span>
				<label class="switch">
					<input
						type="checkbox"
						checked={layers.enabled.includes(l.id)}
						onchange={(e) => setLayerEnabled(l.id, e.currentTarget.checked)}
					/>
					<span class="switch-text">{layers.enabled.includes(l.id) ? 'on' : 'off'}</span>
				</label>
			</div>
		{/each}
		<div class="settings-row">
			<span
				class="settings-label"
				title="Sections that declare no m tag (Alexandria publishes none) render as source unless you answer here — your choice, never a guess"
				>Untagged sections</span
			>
			<select
				class="settings-select"
				value={layers.untagged ?? SOURCE_ID}
				onchange={(e) =>
					setUntaggedFormat(e.currentTarget.value === SOURCE_ID ? null : e.currentTarget.value)}
			>
				<option value={SOURCE_ID}>source (off)</option>
				<!-- Only formats a base exists for: "assume plain text" would be
				     the same as source. -->
				{#each CANONICAL_MIMETYPES.filter((mt) => basesFor(mt).length > 0) as mt (mt)}
					<option value={mt}>{FORMAT_LABEL[mt]}</option>
				{/each}
			</select>
		</div>
		{#if Object.keys(layers.byMimetype).length > 0}
			<div class="settings-row settings-row--stack">
				<span class="settings-label" title="Remembered from the reader's “always for …” button">By format</span>
				<ul class="layer-bindings">
					{#each Object.entries(layers.byMimetype) as [mt, id] (mt)}
						<li>
							<code>{mt}</code> → {id === SOURCE_ID ? 'source' : (layerById(id)?.label ?? id)}
							{#if id !== SOURCE_ID && !layers.enabled.includes(id)}<em>(disabled)</em>{/if}
							<button type="button" onclick={() => bindMimetype(mt, null)}>remove</button>
						</li>
					{/each}
				</ul>
			</div>
		{/if}
		{#if Object.keys(layers.byPublication).length > 0}
			<div class="settings-row settings-row--stack">
				<span class="settings-label" title="Remembered from the reader's “always for this book” button">By book</span>
				<ul class="layer-bindings">
					{#each Object.entries(layers.byPublication) as [coord, id] (coord)}
						<li>
							<code title={coord}>{coord.split(':')[2]} · {coord.split(':')[1].slice(0, 8)}…</code>
							→ {id === SOURCE_ID ? 'source' : (layerById(id)?.label ?? id)}
							{#if id !== SOURCE_ID && !layers.enabled.includes(id)}<em>(disabled)</em>{/if}
							<button type="button" onclick={() => bindPublication(coord, null)}>remove</button>
						</li>
					{/each}
				</ul>
			</div>
		{/if}
		</div>
	</details>

	<details class="settings-group" open>
		<summary class="settings-group-title">Identity</summary>
		<div class="settings-group-body">

		<div class="settings-row">
			<span class="settings-label">Status</span>
			<div class="status-row">
				<span
					class="pill {currentState === 'unlocked'
						? 'pill--online'
						: currentState === 'locked'
							? 'pill--draft'
							: currentState === 'watching'
								? 'pill--local'
								: 'pill--ghost'}"
				>{currentState}</span>
				<span class="pill pill--ghost source-pill">source: {currentSource}</span>
			</div>
		</div>

		{#if signerApps.length > 0 && currentSource !== 'nip55'}
			<!-- Signer apps first on mobile: the lightest way to a SIGNING
			     identity on a phone (watch-only npub stays the lightest way in
			     at all). Only renders inside the Android host with a NIP-55
			     app installed. -->
			<div class="settings-row settings-row--stack" data-tour="signer-app">
				<span class="settings-label">Signer app</span>
				{#each signerApps as signerApp (signerApp.packageName)}
					<button
						class="settings-action"
						onclick={() => connectSignerApp(signerApp)}
						disabled={signerConnecting !== null || app.identityLoading}
					>
						{signerConnecting === signerApp.packageName
							? 'Connecting…'
							: `Sign in with ${signerApp.name}`}
					</button>
				{/each}
				{#if pendingSignerSwitch}
					<span class="settings-hint">
						<strong>{pendingSignerSwitch.app.name}</strong> is signed in as a
						<strong>different identity</strong>
						(<span class="mono">{pendingSignerSwitch.pubkey.slice(0, 16)}…</span>) than the
						npub you are watching. Connect anyway? Your feed and profile will switch to the
						signer's identity.
					</span>
					<div class="action-row">
						<button class="settings-action" onclick={confirmSignerSwitch}>Switch identity</button>
						<button class="settings-action" onclick={() => (pendingSignerSwitch = null)}
							>Cancel</button
						>
					</div>
				{/if}
				<span class="settings-hint">
					Your key stays in the signer app; tendrl sends events there for approval
					(NIP-55). Publication kinds are requested for auto-approval so batch publishes
					sign silently.
				</span>
			</div>
		{/if}

		<div class="settings-row">
			<span class="settings-label">Source</span>
			<div class="radio-group" data-tour="identity-source">
				<label class="radio">
					<input
						type="radio"
						name="identity-source"
						value="engine"
						checked={currentSource === 'engine'}
						onchange={() => pickSource('engine')}
					/>
					<span>engine</span>
				</label>
				<label class="radio" class:radio--disabled={!nip07.available}>
					<input
						type="radio"
						name="identity-source"
						value="nip07"
						disabled={!nip07.available}
						checked={currentSource === 'nip07'}
						onchange={() => pickSource('nip07')}
					/>
					<span>nip07{nip07.available ? '' : ' (no extension)'}</span>
				</label>
				<label class="radio">
					<input
						type="radio"
						name="identity-source"
						value="nip46"
						checked={currentSource === 'nip46'}
						onchange={() => pickSource('nip46')}
					/>
					<span>bunker (nip46)</span>
				</label>
			</div>
		</div>

		{#if currentSource === 'nip46'}
			<div class="settings-row">
				<span class="settings-label">Bunker</span>
				<div class="radio-group" style="flex-direction: column; align-items: flex-start; gap: 4px;">
					{#if bunker}
						<span class="settings-hint" style="margin: 0;">
							{bunker.connected ? '● connected' : '○ connecting…'} · signer
							{bunker.remote_pubkey.slice(0, 12)}… · {bunker.relays.join(', ')}
							{#if bunker.user_pubkey}· signing as {bunker.user_pubkey.slice(0, 12)}…{/if}
						</span>
						{#if bunker.auth_url}
							<span class="settings-hint" style="margin: 0;">
								Approval needed:
								<a href={bunker.auth_url} target="_blank" rel="noopener">open in your signer ↗</a>
								then <button class="sel-btn" onclick={() => app.handleBunkerReconnect()}>retry</button>
							</span>
						{/if}
					{:else}
						<span class="settings-hint" style="margin: 0;">no pairing — choose bunker again to paste a URI</span>
					{/if}
					<span>
						<button class="sel-btn" onclick={() => app.handleBunkerReconnect()}>reconnect</button>
						<button class="sel-btn" onclick={() => app.handleBunkerDisconnect()}>disconnect</button>
					</span>
				</div>
			</div>
			<p class="settings-hint">
				Your key stays in the remote signer; tendrl sends each event there to be signed
				(NIP-44 encrypted, over the bunker's relays). Relay AUTH (NIP-42) goes the same way.
			</p>
		{/if}

		{#if currentSource === 'engine' && (currentState === 'locked' || currentState === 'unlocked')}
			<div class="settings-row">
				<span class="settings-label">Lock after</span>
				<div class="radio-group">
					{#each [0, 5, 15, 30, 60] as mins (mins)}
						<label class="radio">
							<input
								type="radio"
								name="lock-timeout"
								value={mins}
								checked={(app.identityStatus?.lock_timeout_minutes ?? 0) === mins}
								onchange={() => app.handleSetLockTimeout(mins)}
							/>
							<span>{mins === 0 ? 'never' : `${mins}m`}</span>
						</label>
					{/each}
				</div>
			</div>
			<p class="settings-hint">
				Auto-locks the engine key after this much inactivity; unlocking needs the password
				again. Only applies to the engine key — a NIP-07 signer holds its own key.
			</p>
		{/if}

		{#if currentSource === 'engine'}
			{#if currentState === 'none' || currentState === 'watching'}
				{#if currentState === 'watching'}
					<div class="settings-row settings-row--stack">
						{#if app.identityStatus?.npub}
							<span class="settings-label mono">{app.identityStatus.npub}</span>
						{/if}
						<span class="settings-hint">
							Watch-only — your feed, profile, and <strong>by:me</strong> work from this
							npub, but nothing can be signed. Paste an ncryptsec below (or connect
							NIP-07) to sign.
						</span>
						<div class="action-row">
							<button class="settings-action settings-action--danger" onclick={app.handleIdentityLogout}
								>Logout</button
							>
						</div>
					</div>
				{:else}
					<div class="settings-row settings-row--stack">
						<label class="settings-label" for="npub-input">npub (watch-only)</label>
						<input
							id="npub-input"
							class="settings-input"
							bind:value={npubInput}
							placeholder="npub1..."
							spellcheck="false"
							onkeydown={(e) => e.key === 'Enter' && doNpubLogin()}
						/>
						<button class="settings-action" onclick={doNpubLogin} disabled={app.identityLoading}>
							{app.identityLoading ? 'Working…' : 'Watch'}
						</button>
						<span class="settings-hint">
							The lightest way in: browse as yourself — feed, profile, and
							<strong>by:me</strong> scope to this npub. Signing needs a key
							(ncryptsec below, or NIP-07). Never paste an nsec here.
						</span>
					</div>
				{/if}
				<div class="settings-row settings-row--stack">
					<label class="settings-label" for="ncryptsec-input">ncryptsec</label>
					<textarea
						id="ncryptsec-input"
						class="settings-textarea"
						bind:value={ncryptsecInput}
						placeholder="ncryptsec1..."
						rows="2"
						spellcheck="false"
					></textarea>
					<button class="settings-action" onclick={doLogin} disabled={app.identityLoading}>
						{app.identityLoading ? 'Working…' : 'Login'}
					</button>
					<span class="settings-hint">
						Held for this session only — the key never rests in config.toml. Sign in
						again (or via NIP-07) after a restart.
					</span>
				</div>
			{:else if currentState === 'locked'}
				<div class="settings-row settings-row--stack">
					{#if app.identityStatus?.npub}
						<span class="settings-label mono">{app.identityStatus.npub}</span>
					{/if}
					<input
						id="password-input"
						class="settings-input"
						type="password"
						bind:value={passwordInput}
						placeholder="Password"
						onkeydown={(e) => e.key === 'Enter' && doUnlock()}
					/>
					<div class="action-row">
						<button class="settings-action" onclick={doUnlock} disabled={app.identityLoading}>
							{app.identityLoading ? 'Working…' : 'Unlock'}
						</button>
						<button class="settings-action settings-action--danger" onclick={app.handleIdentityLogout}
							>Logout</button
						>
					</div>
				</div>
			{:else if currentState === 'unlocked'}
				<div class="settings-row settings-row--stack">
					{#if app.identityStatus?.npub}
						<span class="settings-label mono">{app.identityStatus.npub}</span>
					{/if}
					{#if app.identityStatus?.seconds_remaining != null}
						<span class="settings-hint"
							>auto-locks in {app.identityStatus.seconds_remaining}s</span
						>
					{/if}
					<div class="action-row">
						<button class="settings-action" onclick={app.handleIdentityLock}>Lock</button>
						<button class="settings-action settings-action--danger" onclick={app.handleIdentityLogout}
							>Logout</button
						>
					</div>
				</div>
			{/if}
		{:else if currentSource === 'nip07'}
			<div class="settings-row settings-row--stack">
				{#if isAutoReconnecting}
					<span class="settings-hint">
						Reconnecting to <strong>window.nostr</strong>… (extension prompt may appear)
					</span>
				{:else}
					<span class="settings-hint">
						Signing requests are routed to <strong>window.nostr</strong>; the engine never
						sees your secret.
					</span>
				{/if}
				{#if app.externalSignerPubkey}
					<span class="settings-label mono">{app.externalSignerPubkey.slice(0, 16)}…</span>
				{/if}
				<div class="action-row">
					<button
						class="settings-action"
						onclick={() => pickSource('nip07')}
						disabled={app.identityLoading || isAutoReconnecting}
						title="Re-register window.nostr (useful if the auto-reconnect was missed)"
					>
						{app.identityLoading || isAutoReconnecting ? 'Working…' : 'Reconnect'}
					</button>
					<button class="settings-action" onclick={() => pickSource('engine')}
						>Disconnect</button
					>
				</div>
			</div>
		{:else if currentSource === 'nip55'}
			<div class="settings-row settings-row--stack">
				{#if isAutoReconnecting}
					<span class="settings-hint">Reconnecting to your signer app…</span>
				{:else}
					<span class="settings-hint">
						Signing requests are routed to your <strong>signer app</strong> (NIP-55); the
						key never enters tendrl. Pre-approved kinds sign silently, everything else
						prompts in the app.
					</span>
				{/if}
				{#if app.externalSignerPubkey}
					<span class="settings-label mono">{app.externalSignerPubkey.slice(0, 16)}…</span>
				{/if}
				<div class="action-row">
					<button class="settings-action" onclick={() => pickSource('engine')}
						>Disconnect</button
					>
					<button
						class="settings-action settings-action--danger"
						onclick={app.handleIdentityLogout}>Logout</button
					>
				</div>
			</div>
		{/if}

		{#if app.identityError}
			<p class="settings-error">{app.identityError}</p>
		{/if}
		</div>
	</details>

	<details class="settings-group">
		<summary class="settings-group-title">Assistant identity</summary>
		<div class="settings-group-body">
		{#if assistantState === 'none'}
			<div class="settings-row settings-row--stack">
				<label class="settings-label" for="assistant-key-input">nsec or ncryptsec</label>
				<textarea
					id="assistant-key-input"
					class="settings-textarea"
					bind:value={assistantKeyInput}
					placeholder="nsec1… or ncryptsec1…"
					rows="2"
					spellcheck="false"
				></textarea>
				<button class="settings-action" onclick={doAssistantLogin} disabled={app.assistantLoading}>
					{app.assistantLoading ? 'Working…' : 'Set assistant'}
				</button>
				<span class="settings-hint">
					Establishes the <strong>by:assistant</strong> identity. An nsec is live
					immediately; an ncryptsec loads locked and needs a password. Stored in your OS
					keyring (never config); a raw nsec is never written to disk.
				</span>
				{#if app.assistantStatus && app.assistantStatus.keyring_available === false}
					<span class="settings-error">
						OS keyring unavailable — the assistant won't persist across a restart.
					</span>
				{/if}
			</div>
		{:else if assistantState === 'locked'}
			<div class="settings-row settings-row--stack">
				{#if app.assistantStatus?.npub}
					<span class="settings-label mono">{app.assistantStatus.npub}</span>
				{/if}
				<input
					id="assistant-password-input"
					class="settings-input"
					type="password"
					bind:value={assistantPasswordInput}
					placeholder="Password"
					onkeydown={(e) => e.key === 'Enter' && doAssistantUnlock()}
				/>
				<div class="action-row">
					<button
						class="settings-action"
						onclick={doAssistantUnlock}
						disabled={app.assistantLoading}
					>
						{app.assistantLoading ? 'Working…' : 'Unlock'}
					</button>
					<button class="settings-action settings-action--danger" onclick={app.handleAssistantLogout}
						>Remove</button
					>
				</div>
				<span class="settings-hint">
					Scoping (<strong>by:assistant</strong>) works while locked; unlock to publish as
					the assistant.
				</span>
			</div>
		{:else}
			<div class="settings-row settings-row--stack">
				{#if app.assistantStatus?.npub}
					<span class="settings-label mono">{app.assistantStatus.npub}</span>
				{/if}
				<div class="action-row">
					<button class="settings-action settings-action--danger" onclick={app.handleAssistantLogout}
						>Remove</button
					>
				</div>
			</div>
		{/if}

		<!-- The assistant's signer can be remote: a bunker (any shell) — the
		     agent's key lives in Amber / nsecbunker, the engine is the NIP-46
		     client. Independent of the user's source above. -->
		<div class="settings-row settings-row--stack">
			<span class="settings-label">Assistant signer</span>
			{#if assistantSource === 'nip46' && assistantBunker}
				<span class="settings-hint" style="margin: 0;">
					{assistantBunker.connected ? '● bunker connected' : '○ bunker connecting…'} · signer
					{assistantBunker.remote_pubkey.slice(0, 12)}… · {assistantBunker.relays.join(', ')}
					{#if assistantBunker.user_pubkey}· signing as {assistantBunker.user_pubkey.slice(0, 12)}…{/if}
				</span>
				{#if assistantBunker.auth_url}
					<span class="settings-hint" style="margin: 0;">
						Approval needed:
						<a href={assistantBunker.auth_url} target="_blank" rel="noopener">open in your signer ↗</a>
						then <button class="sel-btn" onclick={() => app.handleAssistantBunkerReconnect()}>retry</button>
					</span>
				{/if}
				<div class="action-row">
					<button class="settings-action" onclick={() => app.handleAssistantBunkerReconnect()}>Reconnect</button>
					<button class="settings-action settings-action--danger" onclick={() => app.handleAssistantBunkerDisconnect()}>Disconnect bunker</button>
				</div>
			{:else}
				{#if assistantSource === 'nip55'}
					<span class="settings-hint" style="margin: 0;">● signing through the signer app</span>
				{/if}
				<div class="action-row">
					<button class="settings-action" onclick={connectAssistantBunker} disabled={app.assistantLoading}>
						Connect a bunker for the assistant
					</button>
					{#each signerApps as signerApp (signerApp.packageName)}
						<button
							class="settings-action"
							onclick={() => app.handleSelectAssistantNip55Source(signerApp.packageName)}
							disabled={app.assistantLoading}
						>
							Use {signerApp.name} for the assistant
						</button>
					{/each}
				</div>
				<span class="settings-hint">
					Keep the agent's key in Amber (as a second account) or an nsecbunker and let the
					engine sign through it — on desktop and on the phone alike. An engine-side
					nsec/ncryptsec above is the alternative, not a requirement.
				</span>
			{/if}
		</div>
		{#if app.assistantError}
			<p class="settings-error">{app.assistantError}</p>
		{/if}
		</div>
	</details>

	<details class="settings-group">
		<summary class="settings-group-title">Editor</summary>
		<div class="settings-group-body">

		<div class="settings-row">
			<label class="settings-label" for="line-numbers">Line numbers</label>
			<label class="switch">
				<input
					id="line-numbers"
					type="checkbox"
					checked={app.editorLineNumbers}
					onchange={(e) => (app.editorLineNumbers = e.currentTarget.checked)}
				/>
				<span class="switch-text">{app.editorLineNumbers ? 'on' : 'off'}</span>
			</label>
		</div>

		<div class="settings-row">
			<label class="settings-label" for="vim-mode">Vim mode</label>
			<label class="switch">
				<input
					id="vim-mode"
					type="checkbox"
					checked={app.editorVimMode}
					onchange={(e) => (app.editorVimMode = e.currentTarget.checked)}
				/>
				<span class="switch-text">{app.editorVimMode ? 'on' : 'off'}</span>
			</label>
		</div>

		<div class="settings-row">
			<span class="settings-label">Insert from search</span>
			<div class="radio-group">
				{#each ['cursor', 'append'] as opt (opt)}
					<label class="radio">
						<input
							type="radio"
							name="insert-mode"
							value={opt}
							checked={app.editorInsertMode === opt}
							onchange={() => (app.editorInsertMode = opt as EditorInsertMode)}
						/>
						<span>{opt}</span>
					</label>
				{/each}
			</div>
		</div>
		<p class="settings-hint">
			<strong>cursor</strong>: insert at the caret in the plain editor (falls back to append
			when plain mode isn't active).<br />
			<strong>append</strong>: append at the bottom of the document or as a new section block.
		</p>
		</div>
	</details>

	<details class="settings-group">
		<summary class="settings-group-title">Compose</summary>
		<div class="settings-group-body">

		<div class="settings-row">
			<span class="settings-label">Sync mode</span>
			<div class="radio-group">
				{#each ['reactive', 'explicit'] as opt (opt)}
					<label class="radio">
						<input
							type="radio"
							name="sync-mode"
							value={opt}
							checked={app.syncMode === opt}
							onchange={() => (app.syncMode = opt as SyncMode)}
						/>
						<span>{opt}</span>
					</label>
				{/each}
			</div>
		</div>

		<div class="settings-row">
			<span class="settings-label">Button labels</span>
			<div class="radio-group">
				{#each ['icon', 'text'] as opt (opt)}
					<label class="radio">
						<input
							type="radio"
							name="button-labels"
							value={opt}
							checked={app.buttonLabels === opt}
							onchange={() => (app.buttonLabels = opt as ButtonLabels)}
						/>
						<span>{opt}</span>
					</label>
				{/each}
			</div>
		</div>
		</div>
	</details>

	<details class="settings-group" open data-tour="settings-notifications">
		<summary class="settings-group-title">Notifications</summary>
		<div class="settings-group-body">
		<p class="settings-hint">
			What tendrl tells you about — a checkable list of the events it has a
			verb for. What you check is what the 🔔 pill counts on desktop and what
			the ☰ drawer's status row shows on the phone. Never a push: the number
			waits until you open the list.
		</p>
		{#if notifRules.length === 0}
			<p class="settings-hint">{notifErr ?? 'loading the rules…'}</p>
		{:else}
			<div class="notif-table" role="table" aria-label="Notification kinds">
				<div class="notif-row notif-row--head" role="row">
					<span></span><span>kind</span><span>addressed to you when…</span><span>verb</span><span></span>
				</div>
				{#each notifRules.filter((r) => r.fixed) as r (r.key)}
					<div class="notif-row notif-row--fixed" role="row">
						<input type="checkbox" checked disabled aria-label={`${r.label} (always on)`} />
						<span class="notif-kind">{r.kind}</span>
						<span class="notif-rule">{r.label}</span>
						<span class="notif-how">{r.verb.kind === 'act' ? r.verb.label : 'read'}</span>
						<span class="notif-def">default</span>
					</div>
				{/each}
				<div class="notif-sep" aria-hidden="true"></div>
				{#each notifRules.filter((r) => !r.fixed) as r (r.key)}
					<div class="notif-row" role="row">
						<input
							type="checkbox"
							id={`notif-${r.key}`}
							checked={r.on}
							onchange={(e) => setNotif(r.key, { on: (e.currentTarget as HTMLInputElement).checked, how: r.how })}
							aria-label={r.label}
						/>
						<label class="notif-kind" for={`notif-${r.key}`}>{r.kind}</label>
						<label class="notif-rule" for={`notif-${r.key}`}>{r.label}</label>
						<span class="notif-how">
							<select
								value={r.how}
								disabled={!r.on}
								onchange={(e) => setNotif(r.key, { on: r.on, how: (e.currentTarget as HTMLSelectElement).value as 'count' | 'list' })}
								aria-label={`How “${r.label}” shows`}
							>
								<option value="count">count</option>
								<option value="list">list</option>
							</select>
						</span>
						<span class="notif-def">{r.verb.kind === 'act' ? r.verb.label : 'read'}</span>
					</div>
				{/each}
			</div>
		{/if}
		<p class="settings-hint">
			count = adds to the pill number · list = shows in the list only · the
			rule per kind is the engine's, the web never builds the filter · saved
			in <code>notifications.json</code>, never a Nostr event.
		</p>
		</div>
	</details>

	<details class="settings-group">
		<summary class="settings-group-title">Network</summary>
		<div class="settings-group-body">

		<div class="settings-row">
			<span class="settings-label">Default mode</span>
			<div class="radio-group">
				{#each ['auto', 'confirm', 'local'] as opt (opt)}
					<label class="radio">
						<input
							type="radio"
							name="network-mode"
							value={opt}
							checked={networkMode === opt}
							onchange={() => setNetworkMode(opt as NetworkMode)}
						/>
						<span>{opt}</span>
					</label>
				{/each}
			</div>
		</div>
		<p class="settings-hint">
			<strong>auto</strong>: relay fetches run without confirmation.<br />
			<strong>confirm</strong>: every relay fetch raises a confirm modal — useful when bandwidth, privacy, or rate-limits matter.<br />
			<strong>local</strong>: never connects to a relay. Publishing signs and stores locally; to send something, use <em>Broadcast</em> (event menu <kbd>b</kbd>, or the reader's tools).
		</p>

		<div class="settings-row">
			<label class="settings-label" for="walkthrough-toggle">Walkthrough</label>
			<label class="switch">
				<input
					id="walkthrough-toggle"
					type="checkbox"
					checked={discovery.enabled}
					onchange={(e) =>
						e.currentTarget.checked ? rearmDiscovery() : setWalkthroughEnabled(false)}
				/>
				<span class="switch-text">{discovery.enabled ? 'on' : 'off'}</span>
			</label>
		</div>

		<div class="settings-row">
			<span class="settings-label">Reset first-run setup</span>
			<button
				class="settings-action"
				onclick={() => app.resetNetworkModeChoice()}
				title="Re-arm the mode-choice modal + first-run walkthrough for the next load (no data is touched)"
			>
				Reset…
			</button>
		</div>

		<div class="settings-row">
			<span class="settings-label">Reset feature tours</span>
			<button
				class="settings-action"
				onclick={() => {
					rearmFeatureTours();
					app.pushToast('Feature tours re-armed — each panel’s W glows again', 'info');
				}}
				title="Re-arm the on-demand panel tours (mode-line · reader · composer · search · menus) so each W chip replays in full"
			>
				Reset…
			</button>
		</div>
		<p class="settings-hint">
			<strong>Walkthrough</strong>: contextual tips that point out features the first
			time you reach them. Toggling on (re)arms them; off silences them. The mode-line
			<strong>W</strong> button replays them any time.<br />
			<strong>Reset first-run setup</strong>: re-arms the mode-choice modal + first-run walkthrough so they reappear on next load, as if freshly installed (no data is touched).<br />
			<strong>Reset feature tours</strong>: re-arms the on-demand panel walkthroughs — mode-line, reader, composer, search, and event menus — so each <strong>W</strong> chip glows and replays in full. Leaves the first-run walkthrough alone.
		</p>
		</div>
	</details>

	<!-- AI assistant: provider/model/auth channel + per-tool policy. Tool
	     toggles apply live (next agent turn); provider/model/auth persist to
	     config.toml and take effect on the next engine restart. -->
	<details class="settings-group">
		<summary class="settings-group-title">AI assistant</summary>
		<div class="settings-group-body">

		{#if app.providersState}
			<!-- Paid model services (ppq.ai / routstr). The engine owns the
			     accounts; this mirrors the drawer's "agent services" section and
			     opens the same modal. When a service is active it overrides the
			     provider/model below for every agent turn. -->
			<div class="settings-subtitle">Agent services</div>
			{#if app.providersState.configured}
				{#each serviceRows(app.providersState) as r (r.kind)}
					<div class="settings-row">
						<span class="settings-label">
							<span class="svc-dot" class:svc-dot--active={r.active}>{r.active ? '●' : '○'}</span>
							{r.label}
							<span class="ai-tool-cat">{r.detail}</span>
						</span>
						<span class="pill {r.pillClass}">{r.pillLabel}</span>
						<button
							class="settings-action"
							onclick={() => (app.agentServicesModal = { view: 'manage', focus: r.kind })}
							>manage ›</button
						>
					</div>
				{/each}
				{#if !(app.providersState.ppq && app.providersState.routstr)}
					<div class="settings-row">
						<button
							class="settings-action"
							onclick={() => (app.agentServicesModal = { view: 'signup' })}>+ add a service</button
						>
					</div>
				{/if}
				<p class="settings-hint">
					The active service (●) is what the assistant runs on — model, balance and
					funding live in its card. Claude Code and other external harnesses reach
					tendrl over MCP with their own credentials; the engine holds no model key.
				</p>
			{:else}
				<div class="settings-row">
					<span class="settings-label">None set up</span>
					<button
						class="settings-action"
						onclick={() => (app.agentServicesModal = { view: 'signup' })}>add one ›</button
					>
				</div>
				<p class="settings-hint">
					The in-app assistant runs only on an agent service: ppq.ai (one account,
					Lightning-funded, web search built in) or a routstr node (no account, Cashu
					ecash). Pay per use, no subscription. Until one exists, chat turns ask you to
					set one up.
				</p>
			{/if}
		{/if}

		{#if !aiSettings}
			<p class="settings-hint">AI settings unavailable (engine not reachable).</p>
		{:else}
			<div class="settings-subtitle">System prompt</div>
			<p class="settings-hint">
				Prepended to every agent turn, re-read each message. Editable here or on disk
				{#if aiPromptPath}at <code>{aiPromptPath}</code>{/if}.
			</p>
			<textarea
				class="settings-textarea"
				rows="8"
				bind:value={aiPrompt}
				disabled={aiBusy}
				oninput={() => (aiPromptDirty = true)}
			></textarea>
			<div class="settings-row">
				<button
					class="settings-action"
					onclick={saveAiPrompt}
					disabled={aiBusy || !aiPromptDirty}>Save prompt</button
				>
			</div>

			<div class="settings-subtitle">Tools the assistant may use</div>
			{#each aiSettings.tools as tool (tool.name)}
				<div class="settings-row">
					<label class="settings-label" for={`ai-tool-${tool.name}`} title={tool.description}>
						{tool.name}
						<span class="ai-tool-cat">{tool.category}</span>
					</label>
					<label class="switch">
						<input
							id={`ai-tool-${tool.name}`}
							type="checkbox"
							checked={tool.enabled}
							disabled={aiBusy}
							onchange={(e) => toggleAiTool(tool.name, e.currentTarget.checked)}
						/>
						<span class="switch-text">{tool.enabled ? 'on' : 'off'}</span>
					</label>
				</div>
			{/each}
			<p class="settings-hint">
				Tool changes apply immediately to the next message. <code>publish</code>-category tools
				are off by default and broadcast signed events when enabled.
			</p>

			<div class="settings-subtitle">MCP — the same tools for your own agent</div>
			{#if mcpInfo}
				<p class="settings-hint">
					Claude Code, Codex or any MCP harness can call this engine directly, with its own
					credential. Same catalog, same switches as above; relay fetches and broadcasts
					still pause for your confirmation here. Serving at <code>{mcpInfo.url}</code>
					{#if mcpInfo.token_path}
						(token in <code>{mcpInfo.token_path}</code>)
					{/if}
					— {mcpInfo.enabled_tools.length} tools enabled.
				</p>
				<div class="settings-row">
					<code class="mcp-cmd" title={mcpInfo.claude_mcp_add}>{mcpInfo.claude_mcp_add}</code>
					<button class="settings-action" onclick={copyMcpAdd}>Copy</button>
				</div>
			{:else}
				<p class="settings-hint">
					MCP is off (<code>[mcp] enabled = false</code>) or this engine predates it.
				</p>
			{/if}
		{/if}
		</div>
	</details>

	<!-- Media: hosts images load from on their own — <data_dir>/media.json,
	     engine-owned. Loading an image contacts its host, so like relays it is
	     a trust list; any other host's image waits behind show / always. -->
	<details class="settings-group">
		<summary class="settings-group-title">Media</summary>
		<div class="settings-group-body">
			<div class="settings-subtitle">Load images automatically from</div>
			{#each mediaPrefs.hosts as host (host)}
				<div class="settings-row">
					<span class="settings-label">{host} <span class="ai-tool-cat">and its subdomains</span></span>
					<button
						class="settings-action settings-action--danger"
						onclick={() => updateMediaHosts({ remove: [host] })}
						title="Stop loading images from {host} automatically">×</button
					>
				</div>
			{:else}
				<div class="settings-row"><span class="settings-label">{mediaPrefs.loaded ? 'No hosts — every image asks first.' : 'Loading…'}</span></div>
			{/each}
			<div class="settings-row">
				<button class="settings-action" onclick={addMediaHost}>+ add a host</button>
			</div>
			<p class="settings-hint">
				Images in a section (Markdown <code>![…](…)</code>, Org <code>[[…png]]</code>, AsciiDoc
				<code>image::…[]</code>, or a bare link to an image file) render inline when their host is
				on this list. Any other image shows <em>show</em> (load it once) and <em>always show from …</em>
				(add its host here). Loading an image tells its host you are reading this.
			</p>
		</div>
	</details>

	<!-- Narration: TTS recordings of publications stored on Blossom and
	     bound to sections by kind-32176 events. Generation runs on the ppq.ai
	     agent service (above); this block owns where the audio is stored. -->
	<details class="settings-group">
		<summary class="settings-group-title">Narration</summary>
		<div class="settings-group-body">
			<div class="settings-subtitle">Blossom servers</div>
			{#each narServers as url, i (url)}
				<div class="settings-row">
					<span class="settings-label">
						{url.replace(/^https?:\/\//, '')}
						<span class="ai-tool-cat">{i === 0 ? 'uploads go here' : 'mirror target'}</span>
					</span>
					{#if i > 0}
						<button class="settings-action" onclick={() => promoteNarServer(url)} title="Make this the upload target">↑ first</button>
					{/if}
					<button class="settings-action settings-action--danger" onclick={() => removeNarServer(url)} title="Remove">×</button>
				</div>
			{/each}
			<div class="settings-row">
				<button class="settings-action" onclick={() => addNarServer()}>+ add a server</button>
				{#each narSuggested as url (url)}
					<button class="settings-action" onclick={() => addNarServer(url)} title="From your kind-10063 server list">+ {url.replace(/^https?:\/\//, '')}</button>
				{/each}
			</div>
			<p class="settings-hint">
				Narrating a publication speaks each section with ppq.ai TTS, uploads the audio to the
				first server (signed as you, BUD-11), and publishes one kind-32176 event per section
				bound to the exact section version. "Mirror" on a recording copies its blob to the
				other servers. Sections longer than the per-blob cap (20 MiB ≈ 58 min — blossom.band's free
				limit; 100 MiB on its paid plans) upload as several ordered pieces. This list is local — your
				kind-10063 list is only read as suggestions.
			</p>
		</div>
	</details>

	<!-- Embeddings / semantic search. Status + manual sync/reindex for
	     the HNSW vector index, embedded in-process via ONNX. Counts and model
	     health come from /api/v1/embed/status; the buttons drive /embed/sync
	     and /embed/reindex. -->
	<details class="settings-group">
		<summary class="settings-group-title">Embeddings</summary>
		<div class="settings-group-body">

		{#if !app.embeddingStatus?.enabled}
			<div class="settings-row">
				<span class="settings-label">Status</span>
				<span class="pill pill--ghost">disabled</span>
			</div>
			<p class="settings-hint">
				Semantic search (<code>~:query</code>) is off. Set
				<code>enabled = true</code> under <code>[embedding]</code> in
				<code>config.toml</code> and restart — embeddings run in-process (ONNX),
				no extra services required.
			</p>
		{:else}
			{@const e = app.embeddingStatus}
			<div class="settings-row">
				<span class="settings-label">Embeddings</span>
				<div class="status-row">
					<span class="pill {e.embedding_available ? 'pill--online' : 'pill--ghost'}">
						{e.embedding_available ? 'ready' : 'unavailable'}
					</span>
					{#if e.model_ready === false}
						<span class="pill pill--draft">model not downloaded</span>
					{/if}
					{#if e.model}
						<span class="pill pill--ghost source-pill">{e.model}</span>
					{/if}
				</div>
			</div>

			{#if e.model_ready === false}
				<div class="settings-row settings-row--stack">
					<span class="settings-hint">
						The embedding model isn't on this device yet. Semantic search
						(<code>~:query</code>) and embedding wait until it is — a
						<strong>one-time ~90 MB download</strong>, stored with the app's
						data (survives restarts and updates; removed on uninstall).
					</span>
					<button
						class="settings-action"
						onclick={app.handleDownloadEmbeddingModel}
						disabled={app.embeddingDownloading}
						title="Downloads the model (~90 MB, once), then embeds everything eligible. Stays on wifi-length; leave this open until it finishes."
					>
						{app.embeddingDownloading
							? 'Downloading model (~90 MB)…'
							: 'Download model (~90 MB) & embed'}
					</button>
					{#if app.embeddingDownloading}
						<span class="settings-hint">
							Downloading — this can take a minute on the first run; keep the app
							open. It won't need downloading again.
						</span>
					{/if}
				</div>
			{/if}

			<div class="settings-row">
				<span class="settings-label">Index</span>
				<span class="settings-value mono">
					{e.indexed_count} / {e.total_events} embedded
				</span>
			</div>

			{#if (e.stale_count ?? 0) > 0 || (e.missing_sections ?? 0) > 0}
				<div class="settings-row">
					<span class="settings-label">Pending</span>
					<span class="settings-value mono">
						{#if (e.missing_sections ?? 0) > 0}{e.missing_sections} unfetched{/if}{#if (e.missing_sections ?? 0) > 0 && (e.stale_count ?? 0) > 0}, {/if}{#if (e.stale_count ?? 0) > 0}{e.stale_count} stale{/if}
					</span>
				</div>
				{#if (e.missing_sections ?? 0) > 0}
					<div class="settings-row settings-row--stack">
						<button
							class="settings-action"
							onclick={app.handleFetchSections}
							disabled={app.fetchingSections}
							title="Only publication indexes sync with the feed; this pulls the section bodies they reference so they can be read and embedded."
						>
							{app.fetchingSections
								? 'Fetching sections…'
								: `Fetch ${e.missing_sections} section${e.missing_sections === 1 ? '' : 's'} from relays`}
						</button>
						<span class="settings-hint">
							Sections are what semantic search indexes — a feed sync only brings
							the publication indexes. Fetches, then embeds automatically.
						</span>
					</div>
				{/if}
			{/if}

			<div class="settings-row">
				<span class="settings-label">Actions</span>
				<div class="action-row">
					<button
						class="settings-action"
						onclick={app.handleSyncEmbeddings}
						disabled={app.embeddingSyncing}
						title="Embed any events not yet in the vector index."
					>
						{app.embeddingSyncing ? 'Working…' : 'Sync'}
					</button>
					<button
						class="settings-action"
						onclick={app.handleReindexEmbeddings}
						disabled={app.embeddingSyncing}
						title="Rebuild the entire vector index from scratch."
					>
						Reindex
					</button>
				</div>
			</div>
			<p class="settings-hint">
				<strong>Sync</strong>: embed events missing from the index (also runs
				automatically every 60s).<br />
				<strong>Reindex</strong>: drop and rebuild the whole index — use after
				changing the embedding model.
			</p>

			<div class="settings-row">
				<span class="settings-label">Delete</span>
				<div class="action-row">
					<button
						class="settings-action settings-action--danger"
						onclick={() => armEmbedDelete('index')}
						disabled={app.embeddingSyncing || app.embeddingDeleting !== null || (e.indexed_count === 0 && !e.index_bytes)}
						title="Remove the vector index from disk. Your events are untouched; Sync rebuilds it."
					>
						{app.embeddingDeleting === 'index'
							? 'Deleting…'
							: embedDeleteArmed === 'index'
								? 'really delete index?'
								: `Index${e.index_bytes ? ` (${formatBytes(e.index_bytes)})` : ''}`}
					</button>
					<button
						class="settings-action settings-action--danger"
						onclick={() => armEmbedDelete('model')}
						disabled={app.embeddingSyncing || app.embeddingDownloading || app.embeddingDeleting !== null || e.model_ready === false}
						title="Unload the ONNX model and delete its downloaded files. Download it again to embed or run ~: searches."
					>
						{app.embeddingDeleting === 'model'
							? 'Deleting…'
							: embedDeleteArmed === 'model'
								? 'really delete model?'
								: `Model${e.model_bytes ? ` (${formatBytes(e.model_bytes)})` : ''}`}
					</button>
				</div>
			</div>
			<p class="settings-hint">
				<strong>Index</strong>: removes the stored vectors; nothing rebuilds them on
				its own — Sync (or auto-embed, for newly retrieved events) does.
				<strong>Model</strong>: frees the downloaded model; semantic search and
				embedding wait until you download it again.
			</p>
		{/if}
		</div>
	</details>

	<!-- Save Settings moved to the top header. Hint kept here so
	     the explanation stays visible alongside the field group it
	     describes. -->
	<p class="settings-hint settings-hint--footer">
		Save Settings writes editor / compose / network mode / current relay set into <code>config.toml</code>. Survives restarts and is portable to another machine. <code>relays.json</code> + in-memory state stay authoritative at runtime.
	</p>

	<!-- Data / maintenance. Purge wipes the local LMDB cache and
	     re-execs the engine in place (~1 second of unavailability).
	     Relays.json, config.toml, identity ncryptsec are preserved. -->
	<!-- What is actually in the local database: totals, the kind histogram,
	     who wrote it, where it came from. Closed by default — opening it
	     costs a full note-table scan (cached engine-side for a minute). -->
	<details class="settings-group" ontoggle={onInventoryToggle}>
		<summary class="settings-group-title">Inventory</summary>
		<div class="settings-group-body">
		{#if inventoryLoading && !inventory}
			<p class="settings-hint">Scanning the local database…</p>
		{:else if inventoryError}
			<div class="settings-row">
				<span class="settings-label">Inventory</span>
				<span class="settings-error">{inventoryError}</span>
			</div>
			<button class="settings-action" onclick={() => loadInventory(true)}>Retry</button>
		{:else if inventory}
			{@const inv = inventory}
			<div class="settings-row">
				<span class="settings-label">Total events</span>
				<div class="status-row">
					<span class="settings-value mono">{formatCount(inv.total_events)}</span>
					{#if inv.truncated}
						<span class="pill pill--draft" title="The scan hit its ceiling — these numbers are floors.">partial</span>
					{/if}
					<button
						class="settings-action"
						onclick={() => loadInventory(true)}
						disabled={inventoryLoading}
						title="Rescan the database instead of reusing the cached snapshot"
					>
						{inventoryLoading ? 'Scanning…' : 'Refresh'}
					</button>
				</div>
			</div>

			<div class="settings-row">
				<span class="settings-label">Span</span>
				<span class="settings-value mono">{formatDay(inv.oldest)} → {formatDay(inv.newest)}</span>
			</div>
			<div class="settings-row">
				<span class="settings-label">On disk</span>
				<span class="settings-value mono">{formatBytes(inv.db_bytes)}</span>
			</div>
			{#if inv.embedded_events != null}
				<div class="settings-row">
					<span class="settings-label">Embedded</span>
					<span class="settings-value mono">
						{formatCount(inv.embedded_events)} / {formatCount(inv.total_events)}
					</span>
				</div>
			{/if}

			<!-- Kind histogram. Each row runs `k:<kind>` in the search buffer,
			     so the inventory is a way in, not just a readout. -->
			<div class="inv-block">
				<div class="inv-block__head">
					<span class="settings-label">By kind</span>
					<span class="inv-block__meta">{inv.distinct_kinds} distinct</span>
				</div>
				{#each visibleKinds as k (k.kind)}
					<button
						class="inv-row"
						onclick={() => app.openSearchFor(`k:${k.kind}`, k.label ?? `kind ${k.kind}`)}
						title="Search this kind (k:{k.kind})"
					>
						<span class="inv-row__bar" style="width: {(k.count / maxKindCount) * 100}%"></span>
						<span class="inv-row__name">
							{k.label ?? `kind ${k.kind}`}
							<span class="inv-row__key mono">{k.kind}</span>
						</span>
						<span class="inv-row__count mono">{formatCount(k.count)}</span>
					</button>
				{/each}
				{#if inv.kinds.length > KIND_HEAD}
					<button class="inv-more" onclick={() => (showAllKinds = !showAllKinds)}>
						{showAllKinds ? 'Show fewer' : `Show all ${inv.kinds.length}`}
					</button>
				{/if}
			</div>

			<!-- Author histogram — the head of the distribution; the tail is
			     one-event pubkeys. Names are kind-0, resolved engine-side. -->
			<div class="inv-block">
				<div class="inv-block__head">
					<span class="settings-label">By author</span>
					<span class="inv-block__meta">
						{formatCount(inv.distinct_authors)} distinct · top {inv.authors.length}
					</span>
				</div>
				{#each visibleAuthors as a (a.pubkey)}
					<button
						class="inv-row"
						onclick={() => app.openSearchFor(`by:${a.pubkey}`, a.name ?? a.pubkey.slice(0, 8))}
						title="Search this author (by:{a.pubkey})"
					>
						<span class="inv-row__bar" style="width: {(a.count / maxAuthorCount) * 100}%"></span>
						<span class="inv-row__name">
							{a.name ?? 'unknown'}
							{#if !a.name}<span class="inv-row__key mono">{a.pubkey.slice(0, 12)}…</span>{/if}
						</span>
						<span class="inv-row__count mono">{formatCount(a.count)}</span>
					</button>
				{/each}
				{#if inv.authors.length > AUTHOR_HEAD}
					<button class="inv-more" onclick={() => (showAllAuthors = !showAllAuthors)}>
						{showAllAuthors ? 'Show fewer' : `Show all ${inv.authors.length}`}
					</button>
				{/if}
			</div>

			<!-- Provenance: which relays these events arrived from. Not
			     clickable — `relay:` in a search names where to FETCH from,
			     which is a different question from where a stored event came
			     from, and a row that did the wrong thing would mislead. -->
			{#if inv.relays_included && inv.relays.length > 0}
				<div class="inv-block">
					<div class="inv-block__head">
						<span class="settings-label">By relay</span>
						<span class="inv-block__meta">{inv.distinct_relays} seen</span>
					</div>
					{#each inv.relays as r (r.relay)}
						<div class="inv-row inv-row--static">
							<span class="inv-row__bar" style="width: {(r.count / maxRelayCount) * 100}%"></span>
							<span class="inv-row__name mono">{r.relay}</span>
							<span class="inv-row__count mono">{formatCount(r.count)}</span>
						</div>
					{/each}
				</div>
			{/if}

			<p class="settings-hint">
				Snapshot {snapshotAge(inv.generated_at)} · scanned in {inv.scan_ms}ms. The same
				tallies are available per-query in search: <code>count:kind</code> and
				<code>count:by</code> group any result set (e.g.
				<code>k:30040 count:by</code>), and <code>count:NAME</code> groups by a tag.
			</p>
		{:else}
			<p class="settings-hint">Open this section to scan the local database.</p>
		{/if}
		</div>
	</details>

	<details class="settings-group" open>
		<summary class="settings-group-title">Data</summary>
		<div class="settings-group-body">
		<div class="settings-row">
			<span class="settings-label">Purge local cache</span>
			<button
				class="settings-action settings-action--danger"
				onclick={requestPurge}
				disabled={purgeLoading}
				title="Delete cached events, profiles, and ingest queue; engine restarts in ~1s. Useful for testing relay fetches from a cold cache."
			>
				{purgeLoading ? 'Purging…' : 'Purge…'}
			</button>
		</div>
		<p class="settings-hint">
			Deletes the local <code>nostrdb</code> cache (events, profiles, ingest
			queue) and re-execs the engine in place. The next "Pull from your
			profile" then fetches from a cold cache. <code>relays.json</code>, <code>config.toml</code>,
			and the identity ncryptsec are preserved.
		</p>
		</div>
	</details>

	<!-- Registry of everything runnable from the command palette, grouped
	     by what invoking it actually gets you — so "what can I act on"
	     is answerable without trawling the palette. -->
	<details class="settings-group">
		<summary class="settings-group-title">Commands (SPC :)</summary>
		<div class="settings-group-body">
		<p class="settings-hint">
			Everything the command palette offers (<kbd class="cmdreg-kb">SPC :</kbd>,
			<kbd class="cmdreg-kb">:</kbd>, or the modeline <em>commands</em> button),
			grouped by what running it gets you. The checkbox controls whether the
			command appears in the palette (its keybinding keeps working either way).
			Click a binding to rebind: press keys (Space records SPC), Enter saves,
			Esc cancels — a custom binding replaces the default. <em>deferred</em> =
			listed for discoverability but not wired up yet. Stored on this device.
		</p>
		{#each SCOPE_ORDER as scope (scope)}
			<div class="cmdreg-scope">
				<div class="cmdreg-scope-head">
					<span class="cmdreg-scope-label cmdreg-scope-label--{scope}">{SCOPE_META[scope].label}</span>
					<span class="cmdreg-scope-blurb">{SCOPE_META[scope].blurb}</span>
				</div>
				{#each commands.filter((c) => c.scope === scope) as cmd (cmd.id)}
					<div
						class="cmdreg-row"
						class:cmdreg-row--deferred={cmd.deferred}
						class:cmdreg-row--off={isCommandHidden(cmd)}
					>
						<input
							class="cmdreg-vis"
							type="checkbox"
							title="Show in the SPC : command palette"
							checked={!isCommandHidden(cmd)}
							onchange={(e) => setHidden(cmd.id, !e.currentTarget.checked)}
						/>
						<span class="cmdreg-name">{cmd.name}</span>
						<span class="cmdreg-desc">
							{cmd.description}{#if cmd.context}&nbsp;<em class="cmdreg-ctx">needs {cmd.context}</em>{/if}
						</span>
						{#if cmd.deferred}
							<span class="cmdreg-badge">deferred</span>
						{/if}
						{#if cmd.shells?.length === 1}
							<span class="cmdreg-badge cmdreg-badge--shell">{cmd.shells[0]}-only</span>
						{/if}
						{#if capture?.id === cmd.id}
							{#if capture.error}
								<span class="cmdreg-err">{capture.error}</span>
							{/if}
							<input
								class="cmdreg-capture"
								data-entry
								readonly
								bind:this={captureEl}
								value={capture.tokens.join(' ') || 'press keys…'}
								onkeydown={captureKeydown}
								onblur={() => (capture = null)}
							/>
						{:else}
							<button
								class="cmdreg-bindbtn"
								class:cmdreg-bindbtn--custom={commandPrefs.byId[cmd.id]?.keys}
								onclick={() => startCapture(cmd.id)}
								title="Rebind — press keys (Space = SPC), Enter saves, Esc cancels"
							>
								{effectiveKeybinding(cmd) ?? 'bind…'}
							</button>
							{#if commandPrefs.byId[cmd.id]?.keys}
								<button
									class="cmdreg-reset"
									onclick={() => clearBinding(cmd.id)}
									title="Remove custom binding{cmd.keybinding ? ` (default: ${cmd.keybinding})` : ''}"
								>↺</button>
							{/if}
						{/if}
					</div>
				{/each}
			</div>
		{/each}
		</div>
	</details>

	<!-- Registry of every live keybinding: the normal-mode base layer,
	     then the SPC leader tree (flattened from the same tree the
	     which-key popup runs on). -->
	<details class="settings-group">
		<summary class="settings-group-title">Keybindings</summary>
		<div class="settings-group-body">
		<p class="settings-hint">
			Keys work in normal mode (no field focused). This list shows the
			<em>effective</em> tree — custom bindings from the Commands section
			above are already applied. Base keys are reserved and can't be rebound.
		</p>
		<div class="cmdreg-scope">
			<div class="cmdreg-scope-head">
				<span class="cmdreg-scope-label">base keys</span>
				<span class="cmdreg-scope-blurb">The vim-style layer under everything.</span>
			</div>
			{#each BASE_KEYS as k (k.keys)}
				<div class="cmdreg-row">
					<kbd class="cmdreg-kb cmdreg-kb--lead">{k.keys}</kbd>
					<span class="cmdreg-desc">{k.desc}</span>
				</div>
			{/each}
		</div>
		<div class="cmdreg-scope">
			<div class="cmdreg-scope-head">
				<span class="cmdreg-scope-label">SPC leader</span>
				<span class="cmdreg-scope-blurb">The which-key tree, flattened.</span>
			</div>
			{#each leaderBindings as b (b.keys)}
				<div class="cmdreg-row" class:cmdreg-row--deferred={b.deferred}>
					<kbd class="cmdreg-kb cmdreg-kb--lead">{b.keys}</kbd>
					<span class="cmdreg-desc">{b.desc}</span>
					{#if b.deferred}
						<span class="cmdreg-badge">deferred</span>
					{/if}
					<span class="cmdreg-kind">{b.kind}</span>
				</div>
			{/each}
		</div>
		</div>
	</details>
</div>

<style>
	.settings-view {
		flex: 1;
		overflow-y: auto;
		min-height: 0;
		padding: 0 0 24px;
	}

	.settings-header {
		display: flex;
		align-items: center;
		justify-content: space-between;
		gap: 12px;
		padding: 10px 14px;
		font-size: var(--t-xs);
		font-weight: 600;
		color: var(--base6);
		text-transform: uppercase;
		letter-spacing: 0.05em;
		border-bottom: 1px solid var(--panel-border);
	}
	.settings-header-title {
		flex: 1;
		min-width: 0;
	}

	.settings-group {
		border-bottom: 1px solid var(--panel-border);
	}

	/* Collapsed section header — the whole row is the click target. The
	   ::before chevron is the disclosure affordance (native marker hidden);
	   it rotates when the <details> is open. */
	.settings-group-title {
		display: flex;
		align-items: center;
		gap: 8px;
		padding: 12px 16px;
		font-size: var(--t-xs);
		font-weight: 600;
		text-transform: uppercase;
		letter-spacing: 0.05em;
		color: var(--base5);
		cursor: pointer;
		user-select: none;
		list-style: none;
	}
	.settings-group-title::-webkit-details-marker {
		display: none;
	}
	.settings-group-title::before {
		content: '▸';
		font-size: 0.85em;
		line-height: 1;
		color: var(--base5);
		transition: transform 0.12s ease;
	}
	.settings-group[open] > .settings-group-title::before {
		transform: rotate(90deg);
	}
	.settings-group-title:hover {
		color: var(--fg);
		background: color-mix(in srgb, var(--fg) 4%, transparent);
	}
	.settings-group[open] > .settings-group-title {
		color: var(--base6);
	}

	.settings-group-body {
		padding: 2px 16px 12px;
	}

	.svc-dot {
		color: var(--fg-alt);
		margin-right: 4px;
	}
	.svc-dot--active {
		color: var(--state-online);
	}
	.settings-subtitle {
		font-size: var(--t-xs);
		font-weight: 600;
		color: var(--base6);
		margin: 12px 0 4px;
	}

	.settings-textarea {
		width: 100%;
		box-sizing: border-box;
		font-family: var(--font-mono, monospace);
		font-size: var(--t-xs);
		line-height: 1.4;
		padding: 8px;
		border: 1px solid var(--base3);
		border-radius: 4px;
		background: var(--base0);
		color: var(--base7);
		resize: vertical;
	}

	.settings-input {
		flex: 1;
		min-width: 0;
		font-family: var(--font-mono, monospace);
		font-size: var(--t-xs);
		padding: 4px 8px;
		border: 1px solid var(--base3);
		border-radius: 4px;
		background: var(--base0);
		color: var(--base7);
	}

	.ai-tool-cat {
		font-size: var(--t-2xs, 0.7rem);
		color: var(--base5);
		margin-left: 6px;
		text-transform: uppercase;
		letter-spacing: 0.04em;
	}

	.settings-row {
		display: flex;
		align-items: center;
		/* Left-aligned, not space-between: pushing the control to the far
		   panel edge opened a wide gulf between a label and the toggle it
		   drives. Now the label sits in a fixed column and its control sits
		   immediately to the right, so pairs stay close and controls line
		   up vertically down the panel. */
		justify-content: flex-start;
		padding: 6px 0;
		gap: 14px;
	}

	.settings-label {
		font-size: var(--t-sm);
		color: var(--fg);
	}

	/* Appearance toggles laid out on one horizontal line (wraps on narrow
	   panels) instead of stacked rows. Each field is its own label+control
	   cluster. */
	.appearance-controls {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		gap: 10px 24px;
		padding: 6px 0;
	}
	.appearance-field {
		display: flex;
		align-items: center;
		gap: 8px;
	}
	.appearance-field__label {
		font-size: var(--t-sm);
		color: var(--fg);
		white-space: nowrap;
	}

	/* Fixed label column for the standard (non-stacked) rows so every
	   control starts at the same x. Stacked rows (login forms) keep their
	   full-width column layout — a fixed basis there would wrongly size the
	   label's height in the column flow. */
	.settings-row:not(.settings-row--stack) > .settings-label {
		flex: 0 0 12rem;
		min-width: 0;
	}

	.settings-value {
		font-size: var(--t-xs);
		color: var(--base6);
	}

	.settings-hint {
		font-size: var(--t-xs);
		color: var(--base5);
		margin: 4px 0 8px;
		line-height: 1.5;
	}

	.switch {
		display: flex;
		align-items: center;
		gap: 6px;
		cursor: pointer;
	}

	.switch-text {
		font-family: var(--font-mono);
		font-size: var(--t-xs);
		color: var(--base6);
	}

	/* Rows whose control is itself a cluster (the reading knobs) wrap rather
	   than overflow a narrow panel. */
	.settings-row--wrap {
		flex-wrap: wrap;
		align-items: flex-start;
	}

	/* ± counter — the stepper that replaced the text-size preset ladder. */
	.stepper {
		display: inline-flex;
		align-items: center;
		gap: 2px;
		border: 1px solid var(--panel-border);
		border-radius: var(--r-sm);
		padding: 0 2px;
	}
	.stepper button {
		background: none;
		border: none;
		color: var(--id-yours);
		font-size: var(--t-sm);
		line-height: 1;
		padding: 4px 8px;
		cursor: pointer;
	}
	.stepper button:hover:not(:disabled) {
		background: color-mix(in srgb, var(--id-yours) 14%, transparent);
	}
	.stepper button:disabled {
		color: var(--base5);
		opacity: 0.5;
		cursor: default;
	}
	.stepper__val {
		font-family: var(--font-mono);
		font-size: var(--t-xs);
		min-width: 5ch;
		text-align: center;
	}
	.stepper__pct {
		font-family: var(--font-mono);
		font-size: var(--t-3xs);
		color: var(--base5);
	}
	.stepper__reset {
		background: none;
		border: none;
		color: var(--base5);
		font-family: var(--font-mono);
		font-size: var(--t-3xs);
		text-decoration: underline dotted;
		cursor: pointer;
		padding: 2px 4px;
	}
	.stepper__reset:hover:not(:disabled) { color: var(--id-yours); }
	.stepper__reset:disabled { opacity: 0.4; cursor: default; text-decoration: none; }

	.radio-group {
		display: flex;
		/* Wrap at narrow widths — an overflowing row clips its last option
		   ("Large" → "La" on a 390px phone). */
		flex-wrap: wrap;
		gap: 10px;
	}

	.radio {
		display: flex;
		align-items: center;
		gap: 4px;
		font-family: var(--font-mono);
		font-size: var(--t-xs);
		cursor: pointer;
		color: var(--base6);
	}

	.radio input[type='radio']:checked + span {
		color: var(--id-yours);
	}


	.radio--disabled {
		cursor: not-allowed;
		opacity: 0.5;
	}

	.status-row {
		display: flex;
		gap: 6px;
		align-items: center;
	}

	/* Inventory histograms. Each row is a name, a proportional bar behind
	   it, and a right-aligned count — a small-multiple list, so the bar
	   carries the shape of the distribution and the number carries the
	   value. One hue throughout: the rows are one series, not categories. */
	.inv-block {
		display: flex;
		flex-direction: column;
		gap: 1px;
		margin: 10px 0 4px;
	}
	.inv-block__head {
		display: flex;
		align-items: baseline;
		justify-content: space-between;
		gap: 8px;
		margin-bottom: 4px;
	}
	.inv-block__meta {
		font-size: var(--t-2xs);
		color: var(--base6);
	}
	.inv-row {
		position: relative;
		display: flex;
		align-items: center;
		gap: 8px;
		width: 100%;
		padding: 3px 8px;
		border: none;
		border-radius: var(--r-sm);
		background: transparent;
		text-align: left;
		font-size: var(--t-xs);
		color: var(--fg);
		overflow: hidden;
	}
	.inv-row:not(.inv-row--static):hover {
		background: var(--base2);
	}
	.inv-row--static {
		cursor: default;
	}
	.inv-row__bar {
		position: absolute;
		left: 0;
		top: 0;
		bottom: 0;
		background: color-mix(in srgb, var(--blue) 18%, transparent);
		border-radius: var(--r-sm);
		pointer-events: none;
	}
	.inv-row__name {
		position: relative;
		flex: 1;
		min-width: 0;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}
	.inv-row__key {
		color: var(--base6);
		font-size: var(--t-2xs);
		margin-left: 6px;
	}
	.inv-row__count {
		position: relative;
		color: var(--fg-alt, var(--fg));
		font-variant-numeric: tabular-nums;
	}
	.inv-more {
		align-self: flex-start;
		margin-top: 4px;
		padding: 2px 8px;
		font-size: var(--t-2xs);
		color: var(--base6);
	}
	.source-pill {
		font-family: var(--font-mono);
	}

	.settings-row--stack {
		flex-direction: column;
		align-items: stretch;
		gap: 6px;
	}

	.settings-textarea,
	.settings-input {
		font-family: var(--font-mono);
		font-size: var(--t-xs);
		padding: 6px 8px;
		border: 1px solid var(--panel-border);
		border-radius: var(--r-sm);
		background: var(--bg);
		color: var(--fg);
		width: 100%;
		resize: vertical;
		box-sizing: border-box;
	}

	.action-row {
		display: flex;
		gap: 6px;
	}

	.settings-action {
		font-family: var(--font-mono);
		font-size: var(--t-xs);
		padding: 4px 10px;
		border: 1px solid var(--panel-border);
		border-radius: var(--r-sm);
		background: transparent;
		color: var(--fg);
		cursor: pointer;
	}
	.settings-action:hover:not(:disabled) {
		border-color: var(--id-yours);
		color: var(--id-yours);
	}
	.settings-action:disabled {
		opacity: 0.5;
		cursor: not-allowed;
	}
	.settings-action--danger:hover:not(:disabled) {
		border-color: var(--id-draft);
		color: var(--id-draft);
	}

	.settings-error {
		font-size: var(--t-xs);
		color: var(--id-draft);
		margin: 6px 0 0;
		font-family: var(--font-mono);
	}

	.mono {
		font-family: var(--font-mono);
	}

	.settings-hint--footer {
		padding: 12px 16px 0;
		margin: 0;
		font-size: var(--t-xs);
		color: var(--muted);
	}

	/* Data / purge */
	.settings-action--danger {
		border-color: color-mix(in srgb, var(--state-error, var(--red)) 50%, var(--panel-border));
		color: var(--state-error, var(--red));
	}
	.settings-action--danger:hover:not([disabled]) {
		background: color-mix(in srgb, var(--state-error, var(--red)) 14%, transparent);
	}
	.settings-save {
		font-size: var(--t-xs);
		padding: 4px 10px;
		font-family: var(--font-mono);
		background: transparent;
		border: 1px solid var(--panel-border);
		color: var(--muted);
		cursor: pointer;
		border-radius: var(--r-sm);
		font-weight: 500;
		text-transform: none;
		letter-spacing: 0;
	}
	/* Dirty state — current in-memory settings differ from config.toml.
	   Warm tint signals "there's something to save." */
	.settings-save--dirty:not([disabled]) {
		background: color-mix(in srgb, var(--id-forked) 22%, transparent);
		border-color: var(--id-forked);
		color: var(--id-forked);
	}
	.settings-save--dirty:hover:not([disabled]) {
		background: color-mix(in srgb, var(--id-forked) 32%, transparent);
	}
	.settings-save[disabled] {
		opacity: 0.5;
		cursor: not-allowed;
	}

	/* --- Commands / Keybindings registries --- */
	.cmdreg-scope {
		margin: 10px 0 14px;
	}
	.cmdreg-scope-head {
		display: flex;
		align-items: baseline;
		gap: 10px;
		margin-bottom: 4px;
	}
	.cmdreg-scope-label {
		font-family: var(--font-mono);
		font-size: var(--t-2xs);
		font-weight: 600;
		text-transform: uppercase;
		letter-spacing: 0.06em;
		color: var(--id-yours);
		flex-shrink: 0;
	}
	.cmdreg-scope-blurb {
		font-size: var(--t-xs);
		color: var(--base5);
	}
	.cmdreg-row {
		display: flex;
		align-items: baseline;
		gap: 8px;
		padding: 3px 0 3px 10px;
		border-left: 2px solid var(--base2);
		font-size: var(--t-sm);
	}
	.cmdreg-row--deferred {
		opacity: 0.5;
	}
	.cmdreg-name {
		font-family: var(--font-mono);
		font-size: var(--t-xs);
		color: var(--fg);
		flex-shrink: 0;
	}
	.cmdreg-desc {
		color: var(--fg-alt);
		font-size: var(--t-xs);
		flex: 1;
		min-width: 0;
	}
	.cmdreg-ctx {
		color: var(--base5);
		font-style: italic;
	}
	.cmdreg-badge {
		font-family: var(--font-mono);
		font-size: var(--t-3xs);
		text-transform: uppercase;
		letter-spacing: 0.06em;
		color: var(--base5);
		border: 1px dashed var(--base3);
		border-radius: var(--r-sm);
		padding: 0 5px;
		flex-shrink: 0;
	}
	.cmdreg-badge--shell {
		border-style: solid;
		color: var(--fg-alt);
	}
	.cmdreg-kb {
		font-family: var(--font-mono);
		font-size: var(--t-2xs);
		color: var(--base6);
		padding: 0 5px;
		border: 1px solid var(--base2);
		border-radius: var(--r-sm);
		background: var(--base0);
		flex-shrink: 0;
		white-space: nowrap;
	}
	.cmdreg-kb--lead {
		min-width: 90px;
		text-align: left;
	}
	.cmdreg-kind {
		font-family: var(--font-mono);
		font-size: var(--t-3xs);
		color: var(--base4);
		flex-shrink: 0;
	}
	.cmdreg-vis {
		flex-shrink: 0;
		margin: 0;
		accent-color: var(--id-yours);
		cursor: pointer;
	}
	.cmdreg-row--off .cmdreg-name,
	.cmdreg-row--off .cmdreg-desc {
		opacity: 0.45;
	}
	.cmdreg-bindbtn {
		font-family: var(--font-mono);
		font-size: var(--t-2xs);
		color: var(--base6);
		padding: 0 5px;
		border: 1px solid var(--base2);
		border-radius: var(--r-sm);
		background: var(--base0);
		flex-shrink: 0;
		white-space: nowrap;
		cursor: pointer;
	}
	.cmdreg-bindbtn:hover {
		border-color: var(--base4);
	}
	.cmdreg-bindbtn--custom {
		color: var(--id-yours);
		border-color: var(--id-yours);
	}
	.cmdreg-reset {
		font-size: var(--t-xs);
		color: var(--base5);
		background: none;
		border: none;
		padding: 0 2px;
		cursor: pointer;
		flex-shrink: 0;
	}
	.cmdreg-reset:hover {
		color: var(--fg);
	}
	.cmdreg-capture {
		font-family: var(--font-mono);
		font-size: var(--t-2xs);
		color: var(--id-yours);
		width: 130px;
		padding: 0 5px;
		border: 1px solid var(--id-yours);
		border-radius: var(--r-sm);
		background: var(--base0);
		flex-shrink: 0;
		caret-color: transparent;
	}
	.cmdreg-err {
		font-size: var(--t-2xs);
		color: var(--id-forked);
		flex-shrink: 0;
	}
	.mcp-cmd {
		flex: 1;
		min-width: 0;
		font-family: var(--font-mono);
		font-size: calc(var(--t-xs) - 2px);
		color: var(--fg-muted);
		background: var(--bg-surface);
		border: 1px solid var(--panel-border);
		border-radius: var(--r-sm);
		padding: 4px 8px;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}

	/* Settings › Notifications */
	.notif-table {
		display: flex;
		flex-direction: column;
		gap: 2px;
		font: var(--t-xs) / 1.4 var(--font-mono);
	}
	.notif-row {
		display: grid;
		grid-template-columns: 24px 52px 1fr 70px 64px;
		gap: var(--s-2);
		align-items: center;
		padding: var(--s-1) var(--s-2);
		border-bottom: 1px solid var(--panel-border);
	}
	.notif-row--head {
		color: var(--base5);
		font-size: var(--t-3xs);
		letter-spacing: 0.08em;
		text-transform: uppercase;
		border-bottom: 0;
	}
	.notif-row--fixed {
		color: var(--base6);
	}
	.notif-kind {
		color: var(--base7);
	}
	.notif-rule {
		color: var(--fg-alt);
		font-family: var(--font-sans);
	}
	.notif-how select {
		font: var(--t-3xs) / 1.2 var(--font-mono);
		padding: 1px 4px;
		background: var(--panel-bg-soft);
		color: var(--fg);
		border: 1px solid var(--panel-border);
		border-radius: 3px;
	}
	.notif-how,
	.notif-def {
		color: var(--base5);
		font-size: var(--t-3xs);
	}
	.notif-sep {
		height: 1px;
		background: var(--panel-border-strong);
		margin: var(--s-1) 0;
	}
	@media (max-width: 720px) {
		.notif-row {
			grid-template-columns: 24px 44px 1fr;
		}
		.notif-row .notif-how,
		.notif-row .notif-def,
		.notif-row--head span:nth-child(n + 4) {
			display: none;
		}
	}

	/* Layers group — binding lists. */
	.layer-bindings {
		list-style: none;
		margin: 0;
		padding: 0;
		font-size: var(--t-xs);
		display: flex;
		flex-direction: column;
		gap: 4px;
	}
	.layer-bindings li {
		display: flex;
		flex-wrap: wrap;
		gap: 6px;
		align-items: center;
	}
	.layer-bindings em { color: var(--fg-muted); font-style: normal; }
	.layer-bindings button {
		background: transparent;
		border: 0;
		padding: 0;
		color: var(--accent);
		cursor: pointer;
		font: inherit;
		text-decoration: underline;
	}
</style>
