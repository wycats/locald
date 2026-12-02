import { describe, expect, it } from 'vitest';
import { render } from 'svelte/server';
import {
	KEEP_AVAILABLE_DESCRIPTION,
	KEEP_AVAILABLE_LABEL,
	type KeepAvailable
} from '$lib/availability';
import KeepAvailableSetting from './KeepAvailableSetting.svelte';

const outlook = 'locald will not stop its servers automatically.';
const setting = (overrides: Partial<KeepAvailable> = {}): KeepAvailable => ({
	enabled: true,
	changeable: true,
	outlook,
	...overrides
});
const view = (shown: KeepAvailable, busy = false) =>
	render(KeepAvailableSetting, { props: { setting: shown, busy, onChange: () => {} } }).body;

/** The switch's opening tag, or null when no switch is offered. */
const switchTag = (html: string) => html.match(/<button\b[^>]*role="switch"[^>]*>/)?.[0] ?? null;
const attribute = (tag: string, name: string) =>
	tag.match(new RegExp(`\\b${name}="([^"]*)"`))?.[1] ?? null;
/** The text of the element with this id. */
const textOf = (html: string, id: string) =>
	html
		.match(new RegExp(`id="${id}"[^>]*>([\\s\\S]*?)</`))?.[1]
		.replace(/<!--.*?-->/g, '')
		.trim() ?? null;

describe('the keep-available setting', () => {
	it('is one switch, named by its visible label and described by what it means now', () => {
		const html = view(setting());
		const tag = switchTag(html)!;
		expect(html.match(/role="switch"/g)).toHaveLength(1);
		expect(textOf(html, attribute(tag, 'aria-labelledby')!)).toBe(KEEP_AVAILABLE_LABEL);
		const described = attribute(tag, 'aria-describedby')!.split(' ');
		expect(described.map((id) => textOf(html, id))).toEqual([KEEP_AVAILABLE_DESCRIPTION, outlook]);
		expect(attribute(tag, 'aria-checked')).toBe('true');
		expect(attribute(tag, 'aria-disabled')).toBe('false');
		expect(attribute(tag, 'type')).toBe('button');
	});

	it('shows the stored choice in words as well as position', () => {
		const state = (html: string) => html.match(/class="switch-state[^>]*>([^<]*)</)?.[1];
		expect(state(view(setting({ enabled: true })))).toBe('On');
		const off = view(setting({ enabled: false }));
		expect(state(off)).toBe('Off');
		expect(attribute(switchTag(off)!, 'aria-checked')).toBe('false');
	});

	it('keeps showing the stored choice, locked, while an action is in flight or the choice is fixed', () => {
		for (const html of [view(setting(), true), view(setting({ changeable: false }))]) {
			const tag = switchTag(html)!;
			expect(attribute(tag, 'aria-disabled')).toBe('true');
			expect(attribute(tag, 'aria-checked')).toBe('true');
			// Still focusable: a keyboard user keeps their place and can read why it is locked.
			expect(tag).not.toMatch(/\sdisabled(=|\s|>)/);
		}
	});

	it('offers no switch for a choice that is not known, and still says why', () => {
		const html = view(
			setting({ enabled: null, changeable: false, outlook: 'locald has not reported this.' })
		);
		expect(switchTag(html)).toBeNull();
		expect(html).not.toMatch(/aria-checked|>\s*(On|Off)\s*</);
		expect(html).toContain(KEEP_AVAILABLE_LABEL);
		expect(html).toContain('locald has not reported this.');
	});
});
