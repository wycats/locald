import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { defineCollection, z } from 'astro:content';
import { docsLoader } from '@astrojs/starlight/loaders';
import { docsSchema } from '@astrojs/starlight/schema';

const docsChannel =
	process.env.LOCALD_DOCS_CHANNEL === 'nightly' ? 'nightly' : 'stable';

/**
 * Parse `[features.<name>]` entries from the repository root `features.toml`
 * so documentation gating consumes the canonical feature registry directly.
 */
function loadFeatureChannels(): Map<string, string> {
	const here = path.dirname(fileURLToPath(import.meta.url));
	const manifestPath = path.resolve(here, '../../features.toml');
	const content = fs.readFileSync(manifestPath, 'utf8');
	const channels = new Map<string, string>();
	let currentFeature: string | null = null;
	for (const rawLine of content.split(/\r?\n/)) {
		const line = rawLine.trim();
		if (!line || line.startsWith('#')) continue;
		const section = line.match(/^\[features\.([a-z0-9_-]+)\]$/);
		if (section) {
			currentFeature = section[1];
			continue;
		}
		if (line.startsWith('[')) {
			currentFeature = null;
			continue;
		}
		if (currentFeature) {
			const channelMatch = line.match(/^channel\s*=\s*"([a-z0-9_-]+)"$/);
			if (channelMatch) {
				channels.set(currentFeature, channelMatch[1]);
			}
		}
	}
	return channels;
}

const featureChannels = loadFeatureChannels();

const baseLoader = docsLoader();

export const collections = {
	docs: defineCollection({
		loader: {
			name: 'channel-aware-docs-loader',
			async load(context) {
				await baseLoader.load(context);
				for (const [id, entry] of context.store.entries()) {
					const feature = (entry.data as Record<string, unknown> | undefined)?.feature;
					if (typeof feature === 'string' && feature.length > 0) {
						const registeredChannel = featureChannels.get(feature);
						if (!registeredChannel) {
							throw new Error(
								`Doc "${id}" declares unknown feature "${feature}" not found in features.toml`,
							);
						}
						if (docsChannel !== 'nightly' && registeredChannel !== 'stable') {
							context.store.delete(id);
						}
					} else if (
						docsChannel !== 'nightly' &&
						(id === 'experimental' || id.startsWith('experimental/'))
					) {
						context.store.delete(id);
					}
				}
			},
		},
		schema: docsSchema({
			extend: z.object({
				feature: z.string().optional(),
			}),
		}),
	}),
};
