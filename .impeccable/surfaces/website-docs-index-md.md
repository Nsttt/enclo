---
version: 1
slug: "website-docs-index-md"
primary_target: "website/docs/index.md"
related_targets: ["website/docs"]
---

# Docs site

Scope: the whole Rspress docs site in `website/`, home page leading. Mode: Read.

Audience and job: harness users (Claude Code, Codex) setting up enclo. Within seconds of landing on the home page a reader can copy `brew install nsttt/enclo/enclo` and `enclo setup`. Every doc page stays fast to scan for a command or a table.

Constraints: no marketing gloss, no hacker look (green on black, glitch, neon), nothing that reads like generic SaaS docs, nothing that slows reading. "Enclo" is a working name, so no identity hangs on the word. Facts only from PRODUCT.md evidence.

Memorable moment: the home page opens like page one of an assembly booklet: a giant step numeral, one command, a line drawing of what you are doing.

## Direction contract

THESIS: Setup is an assembly booklet: one action per step at booklet scale, giant numerals, a parts list, technical line drawings. It refuses the dark-terminal hero with three feature cards that developer docs default to.

OWN-WORLD: Pure white booklet paper, one black ink (#161616), pencil grey (#8A8A8A) only for secondary drawing lines and muted text at contrast. No accent hue. Archivo: 900 for numerals and headings, 400 for running text; JetBrains Mono for code only. 2px black rules, square corners, no shadows, no rounded cards. Authored SVG line drawings at one stroke weight. Dark mode is the same booklet inverted: black paper, white ink.

STORY: The reader sees that enclo is three steps, copies step 1 and step 2, and understands step 3 is just asking the agent. Reference pages read as the booklet's parts and specifications pages.

FIRST VIEWPORT: Desktop, two halves split by a 2px rule under a booklet top bar. Left: numeral 1 at booklet scale, a line drawing of a laptop passing a project into a sealed box, and the copyable `brew install` command. Right: the headline "Sandboxes for your agent harness", one lede sentence, a parts list of what is in the box drawn as booklet parts with quantities, and steps 2 and 3 as smaller numbered panels, step 2 carrying `enclo setup`. Primary action is copying the commands; Quickstart link sits with step 3.

FORM: Assembly booklet, position 1 on my ordered list (chosen as IMPECCABLE’S PICK over the dealt Airport Wayfinding). seed:5d88aa90d79fc27d. Signature interaction: on the home page the dashed transfer line in the drawing travels once from laptop to box on load (reduced motion: static). Doc pages carry the signature as step numerals in a fixed margin column for numbered headings, booklet-style page turns for previous and next, and a parts-list treatment for reference tables.

FINISH: unreviewed and undocumented is unfinished; this build ends with the finish review, the verdict, DESIGN.md, and every shipping raster carrying its provenance
