import type { APIRoute } from 'astro';

export const GET: APIRoute = ({ site }) => {
	const pages = Object.keys(import.meta.glob('./**/*.astro'))
		.map((p) => p.slice(1).replace(/index\.astro$/, '').replace(/\.astro$/, '/'))
		.sort();
	const urls = pages.map((p) => `<url><loc>${new URL(p, site)}</loc></url>`).join('');
	return new Response(
		`<?xml version="1.0" encoding="UTF-8"?><urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">${urls}</urlset>`,
		{ headers: { 'Content-Type': 'application/xml' } },
	);
};
