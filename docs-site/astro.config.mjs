import { defineConfig } from 'astro/config';
import tailwindcss from '@tailwindcss/vite';

export default defineConfig({
	site: 'https://music-cat.crazylinux.it',
	// The default strips the space between a line break and an inline tag.
	compressHTML: false,
	vite: { plugins: [tailwindcss()] },
});
