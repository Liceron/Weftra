// @ts-check
import { defineConfig } from 'astro/config';
import starlight from '@astrojs/starlight';

const repo = 'https://github.com/Liceron/weftra';

export default defineConfig({
	site: 'https://weftra.liceron.in',
	integrations: [
		starlight({
			title: 'Weftra',
			description: 'Weftra is an open-source visual builder for AI agents and RAG flows, with a Rust engine and server.',
			favicon: '/favicon.svg',
			social: [{ icon: 'github', label: 'GitHub', href: repo }],
			customCss: [
				'@fontsource-variable/geist',
				'@fontsource-variable/geist-mono',
				'@fontsource-variable/bricolage-grotesque',
				'./src/styles/weftra.css',
			],
			components: {
				Footer: './src/components/Footer.astro',
				SiteTitle: './src/components/SiteTitle.astro',
				ThemeProvider: './src/components/ThemeProvider.astro',
			},
			expressiveCode: {
				themes: ['github-dark', 'github-light'],
				defaultProps: { frame: 'code' },
				styleOverrides: {
					borderRadius: '10px',
					borderColor: 'var(--sl-color-hairline)',
					codeFontFamily: "'Geist Mono Variable', ui-monospace, monospace",
					codeFontSize: '0.84rem',
					frames: { shadowColor: 'transparent' },
				},
			},
			lastUpdated: false,
			credits: false,
			disable404Route: true,
			sidebar: [
				{
					label: 'Start',
					items: [
						{ label: 'Getting started', slug: 'docs/getting-started' },
						{ label: 'Import existing flows', slug: 'docs/import-flows' },
					],
				},
				{
					label: 'Studio',
					items: [
						{ label: 'Building flows', slug: 'docs/studio/building-flows' },
						{ label: 'Running and debugging', slug: 'docs/studio/running-and-debugging' },
						{ label: 'Playground and sessions', slug: 'docs/studio/playground' },
						{ label: 'Human in the loop', slug: 'docs/studio/human-in-the-loop' },
					],
				},
				{
					label: 'Reference',
					items: [
						{ label: 'Configuration', slug: 'docs/reference/configuration' },
						{ label: 'REST API', slug: 'docs/reference/rest-api' },
						{ label: 'MCP', slug: 'docs/reference/mcp' },
						{ label: 'Components', slug: 'docs/reference/components' },
						{ label: 'Custom components', slug: 'docs/reference/custom-components' },
					],
				},
				{
					label: 'Operate',
					items: [
						{ label: 'Deployment', slug: 'docs/operate/deployment' },
						{ label: 'Security notes', slug: 'docs/operate/security' },
					],
				},
				{
					label: 'Project',
					items: [
						{ label: 'Status and roadmap', slug: 'docs/project/status' },
						{ label: 'License and credits', slug: 'docs/project/license' },
					],
				},
			],
		}),
	],
});
