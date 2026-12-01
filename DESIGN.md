---
name: Enclo
description: Sandboxes for your agent harness, documented as an assembly booklet in one black ink.
colors:
  ink: "#161616"
  ink-2: "#3a3a3a"
  paper: "#ffffff"
  muted: "#626262"
  pencil: "#8a8a8a"
  rule-light: "#d4d4d4"
  tint: "#f3f3f3"
  tint-2: "#e9e9e9"
  ink-dark: "#f0f0f0"
  ink-2-dark: "#cfcfcf"
  paper-dark: "#121212"
  muted-dark: "#a3a3a3"
  pencil-dark: "#7a7a7a"
  rule-light-dark: "#383838"
  tint-dark: "#1d1d1d"
  tint-2-dark: "#262626"
typography:
  numeral:
    fontFamily: "Archivo Variable, Archivo, system-ui, sans-serif"
    fontSize: "clamp(9rem, 4rem + 13vw, 17rem)"
    fontWeight: 900
    lineHeight: 0.74
    letterSpacing: "-0.04em"
    fontFeature: "'tnum' on"
  numeral-margin:
    fontFamily: "Archivo Variable, Archivo, system-ui, sans-serif"
    fontSize: "4.5rem"
    fontWeight: 900
    lineHeight: 0.8
    letterSpacing: "-0.04em"
    fontFeature: "'tnum' on"
  numeral-mini:
    fontFamily: "Archivo Variable, Archivo, system-ui, sans-serif"
    fontSize: "2.5rem"
    fontWeight: 900
    lineHeight: 0.8
    letterSpacing: "-0.04em"
  display:
    fontFamily: "Archivo Variable, Archivo, system-ui, sans-serif"
    fontSize: "clamp(2.5rem, 1.5rem + 2.6vw, 4rem)"
    fontWeight: 900
    lineHeight: 0.98
    letterSpacing: "-0.035em"
  headline:
    fontFamily: "Archivo Variable, Archivo, system-ui, sans-serif"
    fontSize: "clamp(2.25rem, 1.6rem + 2vw, 3.25rem)"
    fontWeight: 900
    lineHeight: 1.02
    letterSpacing: "-0.03em"
  section:
    fontFamily: "Archivo Variable, Archivo, system-ui, sans-serif"
    fontSize: "1.625rem"
    fontWeight: 800
    lineHeight: 1.15
    letterSpacing: "-0.015em"
  title:
    fontFamily: "Archivo Variable, Archivo, system-ui, sans-serif"
    fontSize: "1.25rem"
    fontWeight: 800
    letterSpacing: "-0.015em"
  item:
    fontFamily: "Archivo Variable, Archivo, system-ui, sans-serif"
    fontSize: "1.0625rem"
    fontWeight: 800
  body:
    fontFamily: "Archivo Variable, Archivo, system-ui, sans-serif"
    fontSize: "1.0625rem"
    fontWeight: 400
    lineHeight: 1.7
  body-small:
    fontFamily: "Archivo Variable, Archivo, system-ui, sans-serif"
    fontSize: "0.9375rem"
    fontWeight: 400
    lineHeight: 1.55
  label:
    fontFamily: "Archivo Variable, Archivo, system-ui, sans-serif"
    fontSize: "0.75rem"
    fontWeight: 800
    letterSpacing: "0.08em"
  code:
    fontFamily: "JetBrains Mono Variable, JetBrains Mono, ui-monospace, monospace"
    fontSize: "0.875rem"
    fontWeight: 500
    lineHeight: 1.75
rounded:
  none: "0px"
spacing:
  xs: "0.5rem"
  sm: "0.75rem"
  md: "1rem"
  lg: "1.25rem"
  xl: "1.75rem"
  2xl: "2rem"
  section: "3.5rem"
  gutter: "clamp(1.25rem, 4vw, 3.5rem)"
components:
  button-copy:
    backgroundColor: "{colors.ink}"
    textColor: "{colors.paper}"
    typography: "{typography.label}"
    rounded: "{rounded.none}"
    padding: "0 1.1rem"
    width: "6.5rem"
  button-copy-hover:
    backgroundColor: "{colors.ink-2}"
    textColor: "{colors.paper}"
  command-field:
    backgroundColor: "{colors.paper}"
    textColor: "{colors.ink}"
    rounded: "{rounded.none}"
    padding: "0.9rem 1.1rem"
  sidebar-item:
    backgroundColor: "{colors.paper}"
    textColor: "{colors.ink}"
    rounded: "{rounded.none}"
  sidebar-item-hover:
    backgroundColor: "{colors.tint}"
  sidebar-item-active:
    backgroundColor: "{colors.ink}"
    textColor: "{colors.paper}"
  tab:
    backgroundColor: "{colors.paper}"
    textColor: "{colors.ink}"
    rounded: "{rounded.none}"
    padding: "0.6rem 1rem"
  tab-selected:
    backgroundColor: "{colors.ink}"
    textColor: "{colors.paper}"
  page-turn:
    backgroundColor: "{colors.paper}"
    textColor: "{colors.ink}"
    rounded: "{rounded.none}"
  page-turn-hover:
    backgroundColor: "{colors.ink}"
    textColor: "{colors.paper}"
  callout:
    backgroundColor: "{colors.paper}"
    textColor: "{colors.ink}"
    rounded: "{rounded.none}"
    padding: "1rem 1.25rem 0.5rem 3.5rem"
  code-title:
    backgroundColor: "{colors.ink}"
    textColor: "{colors.paper}"
    typography: "{typography.label}"
    padding: "0.5rem 1rem"
  inline-code:
    backgroundColor: "{colors.tint}"
    textColor: "{colors.ink}"
    padding: "0.12em 0.35em"
---

# Design System: Enclo

## Overview

**Creative North Star: "The Assembly Booklet"**

Enclo's docs read like the booklet in a flat-pack box: white paper, one black ink, a giant numeral for each step, a parts list with quantities, and technical line drawings of what you are doing. Setup is three steps, and the page shows them at the size a booklet would, so a reader copies `brew install` and `enclo setup` before reading anything else. Reference pages are the booklet's parts and specification pages: ruled tables, plain headings, no decoration.

Everything structural is drawn with rules. A 2px ink rule frames the nav, the sidebar, each page of the home spread, every command, code block, callout and page turn. A 1px light rule separates rows inside a list or table. There is no colour, no shadow and no rounded corner; emphasis comes from weight (Archivo 800 and 900), from scale, and from inverting a surface to ink with paper text. Dark mode is the same booklet printed in reverse, not a second palette.

The world refuses the dark-terminal hero with three feature cards that developer docs default to, and refuses the hacker register (green on black, glitch, neon) that a sandbox product invites. "Enclo" is a working name, so nothing in the system depends on the word.

**Key Characteristics:**
- One ink on paper; grey only for secondary lines, muted text and quiet fills.
- Archivo at 900 and 800 for numerals and headings, 400 for reading; JetBrains Mono for code only.
- 2px ink rules for structure, 1px light rules between rows, square corners everywhere, no shadows.
- Step numerals at booklet scale, in a margin column on wide screens.
- Authored SVG line drawings at one stroke weight, in the same ink.
- Selection is inversion: the active item becomes an ink block with paper text.

## Colors

A single near-black ink on white paper, with a short ladder of greys that never becomes a second voice.

### Primary
- **Booklet Ink** (ink): every heading, numeral, body line, link, rule, icon stroke, button fill and selected state. It is the only colour that carries meaning.
- **Soft Ink** (ink-2): the lede, step-panel paragraphs, string and parameter tokens in code, and the hover fill of a copy button. A half-step down from the ink, never used for headings.

### Neutral
- **Booklet Paper** (paper): the page, every box interior, and the text on any ink-filled surface.
- **Muted Grey** (muted): secondary text that must still be read: captions, notes, sidebar and outline section labels, table-of-contents items at rest, descriptions under list items, code comments. It holds about 6:1 on paper.
- **Pencil Grey** (pencil): secondary drawing lines in the SVG figures (the ground line, the inner screen, filler lines), link underlines at rest, and the scrollbar thumb. Not a text colour.
- **Light Rule** (rule-light): the 1px rule between rows of a table, parts list, asks list or contents, and between tab labels.
- **Tint** (tint): quiet fills only: inline code, the code inside callouts, hover on sidebar items and unselected tabs.
- **Tint 2** (tint-2): the second quiet fill, used as the lighter brand step in Rspress's variable set.

Dark mode inverts each of these one for one (the `-dark` tokens): paper becomes near-black, ink becomes near-white, rules and tints step the same way.

### Named Rules
**The One Ink Rule.** There is no accent hue. Links, buttons, selection, callouts of every type, syntax highlighting and the page-load bar are all the ink. If something needs to stand out, make it heavier, bigger, or inverted.

**The Pencil Is Not Text Rule.** Pencil grey draws lines; muted grey sets text. Do not set readable text in pencil grey.

**The Inverted Booklet Rule.** Dark mode is the same booklet in reverse: swap paper and ink, keep every rule, weight and layout. No dark-only colour.

## Typography

**Display Font:** Archivo Variable (with Archivo, system-ui, sans-serif), self-hosted through Fontsource
**Body Font:** Archivo Variable at 400
**Label/Mono Font:** JetBrains Mono Variable (with JetBrains Mono, ui-monospace, monospace), code only

**Character:** One grotesque carries the whole booklet, from a 17rem numeral down to a 0.75rem label, so hierarchy is weight and size, not a font change. The mono appears only where a reader copies or reads code. Stylistic set `ss01` is on for all text.

### Hierarchy
- **Numeral** (900, clamp(9rem, 4rem + 13vw, 17rem), 0.74): the home page's step 1, set at booklet scale with tabular figures.
- **Margin Numeral** (900, 4.5rem, 0.8): the numeral of a numbered doc heading ("1. Install"), hung in the margin; 3.5rem when stacked above the heading.
- **Mini Numeral** (900, 2.5rem, 0.8): steps 2 and 3 in the home page's step panels.
- **Display** (900, clamp(2.5rem, 1.5rem + 2.6vw, 4rem), 0.98): the home headline, max 16ch, balanced.
- **Headline** (900, clamp(2.25rem, 1.6rem + 2vw, 3.25rem), 1.02): a doc page's h1. The home spread's own section headings (Ask in plain words, Contents) use 900 at clamp(1.75rem, 1.2rem + 1.4vw, 2.5rem).
- **Section** (800, 1.625rem, 1.15): a doc h2, always under a 2px ink rule with 1rem above the text and 3.5rem of space before the rule.
- **Title** (800, 1.25rem): a doc h3. h4 is 800 at body size.
- **Item** (800, 1.0625rem): names in lists: parts, contents entries, step-panel titles, page-turn titles (1.125rem).
- **Body** (400, 1.0625rem, 1.7): the reading column, max 46rem wide.
- **Body Small** (400, 0.9375rem, 1.45 to 1.6): table cells, callout content, notes, descriptions under list items.
- **Label** (800, 0.75rem, 0.07em to 0.08em, uppercase): section labels in the sidebar and outline, table headers, code-block titles, callout titles (0.8125rem), the parts-list head, copy buttons, page-turn labels.
- **Code** (JetBrains Mono 500, 0.875rem in blocks with 1.75 line height; 0.85em inline; clamp(0.95rem, 0.8rem + 0.5vw, 1.25rem) in the home command fields).

### Named Rules
**The Open Word Rule.** Archivo's heavy weights close up word spaces. Every heading, title, item name, sidebar item and nav title at 800 or 900 gets `word-spacing: 0.1em`.

**The Tracking Floor Rule.** Negative tracking grows with size but stops at -0.04em, the numerals' value. Nothing is tracked tighter.

**The Mono Is For Code Rule.** JetBrains Mono sets commands, code blocks, inline code and sandbox identifiers in drawings, nothing else. Labels and buttons are Archivo.

## Layout

Doc pages use Rspress's three columns: a 280px sidebar ruled off on the right with 2px ink, a reading column capped at 46rem with body text at 1.7 line height, and the outline on the right. The nav is 64px tall over a 2px ink rule.

Numbered headings ("1. Install") split into a numeral and a heading. At 1180px and wider the numeral hangs in a margin column, right-aligned 1.5rem outside the reading column, level with the heading's rule. Below 1180px it stacks above the heading at 3.5rem. The outline and the heading anchor keep the heading as written.

The home page is a two-page spread: two equal columns split by a 2px ink rule, the first spread at least one viewport tall below the nav. Page padding is clamp(2rem, 3.2vw, 2.75rem) vertically and a gutter of clamp(1.25rem, 4vw, 3.5rem) horizontally. Left page: numeral 1, the transfer drawing, the install command. Right page: headline, lede, steps 2 and 3 as two ruled panels, then the parts list. Steps 2 and 3 sit above the parts list so both commands are in the first viewport at 1366x768. A second spread holds the asks and the contents.

Below 960px the spread becomes one column in reading order: headline, lede, step 1 (numeral beside the drawing, command full width), steps 2 and 3, then the parts list. Below 560px the step panels stack and the command fields shrink to 0.8125rem with the `$` prompt dropped.

Spacing steps in use: 0.5rem, 0.75rem, 1rem, 1.25rem, 1.75rem, 2rem and 3.5rem, plus the gutter.

### Named Rules
**The Margin Numeral Rule.** A step numeral lives in the margin when there is a margin (1180px and up) and stacks above its heading when there is not. It never sits inline in the heading text.

## Elevation & Depth

The system is flat. Every Rspress shadow token is set to none, and depth is never simulated. Things that float (the search modal, the Markdown options menu, hover groups) are a paper box with a 2px ink rule. Hierarchy comes from rules and inversion: a selected or hovered surface becomes an ink block.

### Named Rules
**The Ruled Box Rule.** A surface that sits above the page gets a 2px ink border, not a shadow. The page-load bar is a plain 3px ink rule with no glow.

## Shapes

Every box has square corners: Rspress's radius tokens are 0, and buttons, tabs, sidebar items, code blocks, callouts, search and page turns are all overridden to 0. Structure is drawn with two weights of rule: 2px ink for anything that frames or divides (nav, sidebar, spreads, boxes, the rule above each h2, the top and bottom of a table, a table's header row) and 1px light rule between rows inside a list or table. Lists use square bullets in ink.

The line drawings are authored SVG at one stroke weight: 3 units in ink for the subject, 2 units in pencil for secondary lines, with round joins and caps so a drawn line reads as a pen line, inside square-cornered compositions. Part icons are 2.75rem; ask marks are 3rem. The nav mark is a square outline in 3px ink with a filled square at its centre, drawn in CSS.

### Named Rules
**The Two Rules Rule.** 2px ink frames and divides; 1px light rule separates rows. Boxes and dividers take no other border weight and no dashed or dotted border. Drawings are exempt: the SVG strokes, the 3px nav mark and the dashed transfer line are drawn, not borders.

## Components

### Buttons
Tactile ink blocks that do one thing.
- **Shape:** square (0).
- **Copy button:** ink fill, paper text, Archivo 800 at 0.75rem, uppercase, 0.08em tracking, 0 1.1rem padding, at least 6.5rem wide (4.75rem inside a step panel). It reads "Copy", then "Copied" for 1.6s.
- **Hover / Focus / Active:** hover fades to soft ink over 0.15s ease-out; active nudges 1px down; focus draws a paper outline inset 5px inside the ink.
- **Outlined controls** (Rspress's copy-code, Copy Markdown, search): paper with a 2px ink border, weight 700.

### Command Field
The thing the reader came to copy. A 2px ink box in JetBrains Mono 500: the command on the left with a muted `$` prompt, the copy button flush on the right filling the box's height. The command never wraps; it scrolls sideways if it must. If the clipboard refuses, the command text is selected instead.

### Navigation
- **Top bar:** 64px, paper, 2px ink rule below. The site name is Archivo 900 at 1.375rem beside the square nav mark. Items are 600 weight; hover and active add a 2px underline offset 0.45em, no fill.
- **Sidebar:** section labels in the Label style in muted grey. Items are 500 at 0.9375rem in ink; hover fills with tint; the active item inverts to an ink block with paper text at 700.
- **Outline:** label in muted grey; items muted at rest, ink when hovered or current.
- **Links in text:** ink at 600 with a 1px pencil underline offset 0.2em; on hover the underline turns ink and thickens to 2px over 0.15s.

### Tabs
A row of labels over a 2px ink rule, each 700 at 0.875rem with 0.6rem 1rem padding and a 1px light rule between them. The selected tab inverts to ink. Unselected tabs fill with tint on hover.

### Code Blocks
Paper with a 2px ink border and code at 0.875rem with 1.75 line height. Syntax highlighting uses only ink, soft ink and muted grey: structure in ink, strings and parameters in soft ink, comments and punctuation muted. A titled block carries an ink title bar with the title in the Label style in paper. Inline code sits on a tint fill, 0.85em, 500 weight, no border.

### Tables (Parts List)
A specification table: 2px ink rule above and below, a 2px ink rule under the header row, headers in the Label style, cells in Body Small with a 1px light rule between rows, first column at 600 weight, tabular figures. No zebra stripes and no row hover.

### Callouts
A boxed note: paper with a 2px ink border, padded 1rem 1.25rem 0.5rem with 3.5rem on the left for a drawn mark at 1.4rem. The title is in the Label style at 0.8125rem; the content is Body Small.

**The Drawn Mark Rule.** Every callout type (note, tip, info, important, warning, danger, details) is the same ink box. A drawn mark tells them apart: a circled "i" for note, tip, info, important and details; a triangle with an exclamation for warning and danger. No colour per type.

### Page Turns
Previous and next links are 2px ink boxes with a Label-style direction line and an 800 title at 1.125rem. On hover the whole box inverts to ink over 0.15s ease-out.

### Step Panel (signature)
On the home page, steps 2 and 3 are two panels inside one 2px ink box, divided by a 2px ink rule: a Mini Numeral, an Item-weight title, then the command or the instruction. They stack below 560px.

### Parts List (signature)
"In the box": a Label-style head over a 2px ink rule, then rows of a 2.75rem drawn icon, a quantity in Archivo 900 at 1.5rem with tabular figures ("1×", "9×", "0×"), and a name in Item weight over a muted description, each row ending on a 1px light rule.

### Contents List
Rows of an Item-weight title over a muted description, each ending on a 1px light rule. On hover the row slides 0.5rem right over 0.2s with cubic-bezier(0.16, 1, 0.3, 1) and the title takes a 2px underline.

### Transfer Drawing (signature motion)
The home figure: a laptop passing a project along a dashed line into a sealed box labelled with a sandbox id in mono. On load the dashed line travels from laptop to box (1.6s, starting at 0.3s), the arrowhead arrives (0.5s at 1.3s), then the lid closes (0.6s at 1.7s), all on cubic-bezier(0.16, 1, 0.3, 1). Under `prefers-reduced-motion` the drawing is static and complete. It plays once; nothing loops.

## Do's and Don'ts

### Do:
- **Do** draw every colour from the ink, paper and grey tokens; express emphasis through weight, scale or inversion to an ink block.
- **Do** frame and divide with a 2px ink rule and separate rows with a 1px light rule.
- **Do** keep every box square-cornered (0) and every surface shadowless; give floating surfaces a 2px ink border.
- **Do** set numerals and headings in Archivo 900 or 800 with `word-spacing: 0.1em`, and stop negative tracking at -0.04em.
- **Do** write numbered steps as "1. Install" headings so the numeral moves into the margin column at 1180px and up.
- **Do** set every command a reader copies in a command field or code block in JetBrains Mono, one command per step.
- **Do** make new illustrations as authored SVG line drawings: 3-unit ink strokes, 2-unit pencil strokes for secondary lines, round joins, no fills except small ink details.
- **Do** keep motion to one-time, purposeful reveals on cubic-bezier(0.16, 1, 0.3, 1), and leave the final state static under reduced motion.
- **Do** tell callout types apart with the drawn mark only.

### Don't:
- **Don't** introduce an accent hue, including for links, callout types, syntax tokens or focus rings.
- **Don't** add a dark-terminal hero, green-on-black, glitch or neon treatment.
- **Don't** use box shadows, glows or blurred backdrops.
- **Don't** round the corners of boxes, buttons, tabs, inputs or callouts.
- **Don't** set readable text in pencil grey (#8a8a8a); use muted grey.
- **Don't** use JetBrains Mono for labels, buttons or headings.
- **Don't** give a box or divider any border other than 2px ink or 1px light rule, and never a dashed one.
- **Don't** hang identity on the word "Enclo"; it is a working name.
