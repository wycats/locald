import { defineCollection, z } from 'astro:content';
import { docsLoader } from '@astrojs/starlight/loaders';
import { docsSchema } from '@astrojs/starlight/schema';

const docsChannel =
	process.env.LOCALD_DOCS_CHANNEL === 'nightly' ? 'nightly' : 'stable';

const baseLoader = docsLoader();

export const collections = {
	docs: defineCollection({
		loader: {
			name: 'channel-aware-docs-loader',
			async load(context) {
				await baseLoader.load(context);
				if (docsChannel !== 'nightly') {
					for (const [id, entry] of context.store.entries()) {
						const feature = (entry.data as Record<string, unknown> | undefined)?.feature;
						if (typeof feature === 'string' && feature.length > 0) {
							context.store.delete(id);
						} else if (id === 'experimental' || id.startsWith('experimental/')) {
							context.store.delete(id);
						}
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
