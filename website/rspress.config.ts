import { defineConfig } from '@rspress/core';

const repo = 'https://github.com/Nsttt/enclo';
const site = 'https://enclo.nstlopez.com';

/**
 * The link preview card, made from og/card.html by og/render.sh. Rspress
 * writes og:title, og:description and og:type from each page's frontmatter;
 * these add what a large preview on X, Slack, Discord or LinkedIn needs.
 */
const card = {
  url: `${site}/og.png`,
  width: '1200',
  height: '630',
  alt: 'Sandboxes for your agent harness: a project goes from a laptop into a sealed box. enclo.',
};

/** The page's address as the sitemap gives it: no trailing slash, no .html. */
const pageUrl = (routePath: string) =>
  routePath === '/' ? `${site}/` : `${site}${routePath.replace(/\/$/, '')}`;

export default defineConfig({
  root: 'docs',
  siteOrigin: site,
  title: 'Enclo',
  description:
    'Local microVM sandboxes for AI agent harnesses like Claude Code and Codex.',
  logoText: 'enclo',
  head: [
    ['meta', { property: 'og:site_name', content: 'Enclo' }],
    (route) => ['meta', { property: 'og:url', content: pageUrl(route.routePath) }],
    (route) => ['link', { rel: 'canonical', href: pageUrl(route.routePath) }],
    ['meta', { property: 'og:image', content: card.url }],
    ['meta', { property: 'og:image:type', content: 'image/png' }],
    ['meta', { property: 'og:image:width', content: card.width }],
    ['meta', { property: 'og:image:height', content: card.height }],
    ['meta', { property: 'og:image:alt', content: card.alt }],
    ['meta', { name: 'twitter:card', content: 'summary_large_image' }],
    ['meta', { name: 'twitter:image', content: card.url }],
    ['meta', { name: 'twitter:image:alt', content: card.alt }],
  ],
  themeConfig: {
    socialLinks: [{ icon: 'github', mode: 'link', content: repo }],
    editLink: {
      docRepoBaseUrl: `${repo}/tree/main/website/docs`,
    },
  },
});
