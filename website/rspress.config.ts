import { defineConfig } from '@rspress/core';

const repo = 'https://github.com/Nsttt/enclo';

export default defineConfig({
  root: 'docs',
  siteOrigin: 'https://enclo.nstlopez.com',
  title: 'Enclo',
  description:
    'Local microVM sandboxes for AI agent harnesses like Claude Code and Codex.',
  logoText: 'enclo',
  themeConfig: {
    socialLinks: [{ icon: 'github', mode: 'link', content: repo }],
    editLink: {
      docRepoBaseUrl: `${repo}/tree/main/website/docs`,
    },
  },
});
