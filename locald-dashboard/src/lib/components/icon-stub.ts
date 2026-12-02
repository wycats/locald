/**
 * A stand-in for the `lucide-svelte` module in server-rendered component tests.
 * Compiling the real icon barrel takes most of a minute, and icons are not what
 * those tests read, so every icon renders as nothing.
 */
export function iconStub(): Record<string, () => void> {
	const icon = () => {};
	const isIcon = (name: string | symbol) => typeof name === 'string' && name !== 'then';
	return new Proxy(
		{},
		{
			has: (_, name) => isIcon(name),
			get: (_, name) => (isIcon(name) ? icon : undefined)
		}
	);
}
