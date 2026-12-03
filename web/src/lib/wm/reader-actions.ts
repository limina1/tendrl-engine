// Commands the shell sends to a mounted reader, by buffer id. A leaf module
// (no registry import → no init cycle): the reader adds itself in an $effect
// and removes itself on teardown; the leader / M-x looks up the focused one.
// A plain Map — nothing renders from it.

export type ReaderActions = {
	/** Open the highlights drawer and put the keyboard in it (or, from
	 *  inside it, close it). */
	toggleHighlights: () => void;
};

export const readerActions = new Map<string, ReaderActions>();

/** True while a leader chord (SPC …) is being typed. A panel that takes
 *  single-letter keys of its own (the highlights drawer's j/k/h/l/p/v/m)
 *  lets them through then, so the chord's next key reaches the shell.
 *  Written by the shell; a plain object — nothing renders from it. */
export const shellKeys = { leaderPending: false };
