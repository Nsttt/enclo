import { Link } from '@rspress/core/theme';
import { useEffect, useRef, useState } from 'react';
import { HARNESS_NAMES, HarnessMarks } from './HarnessMarks';

const SITE = 'https://enclo.nstlopez.com';
const BREW = 'brew install nsttt/enclo/enclo';
const SETUP = 'enclo setup';

/**
 * What the reader pastes into their agent. The guide it points at
 * (docs/public/install.md) does steps 1 and 2, asks before anything that
 * needs sudo, and asks before touching the project's agent instructions.
 */
const AGENT_PROMPT = `Follow ${SITE}/install.md to set up enclo. Then ask whether I want sandbox guidance added to this repo’s agent instructions.`;

/**
 * The install command for each system. Windows gets PowerShell's: it is on
 * every Windows, and the scripts work out the rest themselves.
 */
const INSTALLS = {
  unix: {
    system: 'macOS or Linux',
    prompt: '$',
    command: `curl -fsSL ${SITE}/install.sh | sh`,
  },
  windows: {
    system: 'Windows',
    prompt: 'PS>',
    command: `irm ${SITE}/install.ps1 | iex`,
  },
} as const;

type System = keyof typeof INSTALLS;

function onWindows() {
  const nav = navigator as Navigator & { userAgentData?: { platform?: string } };
  const platform = nav.userAgentData?.platform || nav.platform || '';
  return /^win/i.test(platform) || /Windows NT/.test(nav.userAgent);
}

function CopyCommand({
  command,
  label,
  prompt = '$',
}: {
  command: string;
  label: string;
  prompt?: string;
}) {
  const [copied, setCopied] = useState(false);
  const timer = useRef<ReturnType<typeof setTimeout>>(undefined);

  useEffect(() => () => clearTimeout(timer.current), []);

  const copy = async () => {
    try {
      await navigator.clipboard.writeText(command);
    } catch {
      // Clipboard refused (insecure context or no permission): select the
      // text so the reader can copy it by hand.
      const code = document.getElementById(`cmd-${label}`);
      if (code) window.getSelection()?.selectAllChildren(code);
      return;
    }
    setCopied(true);
    clearTimeout(timer.current);
    timer.current = setTimeout(() => setCopied(false), 1600);
  };

  return (
    <div className="bk-cmd">
      <code id={`cmd-${label}`} data-prompt={prompt}>
        {command}
      </code>
      <button
        type="button"
        className="bk-copy"
        onClick={copy}
        aria-label={copied ? `Copied ${command}` : `Copy ${command}`}
      >
        <span aria-live="polite">{copied ? 'Copied' : 'Copy'}</span>
      </button>
    </div>
  );
}

/**
 * Step 1: the command for the reader's system. The page is rendered with the
 * macOS and Linux one, and a Windows visitor gets PowerShell's once it loads.
 * The link under it shows the other, for installing on another machine.
 */
function InstallCommand() {
  const [system, setSystem] = useState<System>('unix');

  useEffect(() => {
    if (onWindows()) setSystem('windows');
  }, []);

  const other: System = system === 'unix' ? 'windows' : 'unix';
  const { prompt, command } = INSTALLS[system];

  return (
    <>
      <CopyCommand key={system} command={command} label="install" prompt={prompt} />
      <p className="bk-note">
        {system === 'unix' ? (
          <>
            For Apple silicon Macs and Linux x86-64, in a terminal. Or with Homebrew:{' '}
            <code>{BREW}</code>
          </>
        ) : (
          <>For Windows x86-64 in PowerShell (requires the Windows Hypervisor Platform).</>
        )}
      </p>
      <p className="bk-note">
        <button type="button" className="bk-switch" onClick={() => setSystem(other)}>
          On {INSTALLS[other].system}?
        </button>
      </p>
    </>
  );
}

/**
 * Step 1's first option, steps 1 and 2 handed to the reader's agent: the
 * button copies a prompt that sends the agent to install.md. If the
 * clipboard refuses, the prompt is shown and selected to copy by hand.
 */
function AgentSetup() {
  const [state, setState] = useState<'idle' | 'copied' | 'failed'>('idle');
  const timer = useRef<ReturnType<typeof setTimeout>>(undefined);

  useEffect(() => () => clearTimeout(timer.current), []);

  // Counts failed attempts so a retry selects the fallback prompt again.
  const [failures, setFailures] = useState(0);

  useEffect(() => {
    if (failures === 0) return;
    const prompt = document.getElementById('bk-agent-prompt');
    if (prompt) window.getSelection()?.selectAllChildren(prompt);
  }, [failures]);

  const copy = async () => {
    try {
      await navigator.clipboard.writeText(AGENT_PROMPT);
    } catch {
      clearTimeout(timer.current);
      setState('failed');
      setFailures((count) => count + 1);
      return;
    }
    setState('copied');
    clearTimeout(timer.current);
    timer.current = setTimeout(() => setState('idle'), 2500);
  };

  return (
    <div className="bk-agent">
      <button type="button" className="bk-agent__button" onClick={copy}>
        <span>Onboard your agent</span>
        <HarnessMarks />
        <span className="bk-visually-hidden">
          : copies a setup prompt for {HARNESS_NAMES.join(', ')}
        </span>
      </button>
      <p className="bk-agent__toast" role="status">
        {state === 'copied' && 'Prompt copied: paste it into your agent'}
        {state === 'failed' && 'Couldn’t copy. The prompt is selected below: copy it by hand.'}
      </p>
      {state === 'failed' && (
        <p className="bk-note">
          <code id="bk-agent-prompt">{AGENT_PROMPT}</code>
        </p>
      )}
    </div>
  );
}

/** A laptop, a project passing out of it, and the sealed box it goes into. */
function TransferDrawing() {
  return (
    <svg viewBox="0 0 520 250" role="img" aria-labelledby="bk-fig-title">
      <title id="bk-fig-title">
        A laptop beside a sealed box. A dashed line carries a project from
        the laptop into the box.
      </title>
      <path className="bk-draw bk-draw--pencil" d="M0 214H520" />
      {/* Laptop */}
      <rect className="bk-draw" x="28" y="58" width="176" height="118" />
      <rect className="bk-draw bk-draw--pencil" x="40" y="70" width="152" height="94" />
      <path className="bk-draw" d="M10 190H222L236 206H-4Z" />
      <path className="bk-draw" d="M4 176H228V190" />
      {/* A project on the screen */}
      <path className="bk-draw" d="M86 104h22l7 8h31v34H86Z" />
      <path className="bk-draw bk-draw--pencil" d="M96 126h40M96 135h28" />
      {/* Transfer */}
      <path className="bk-draw bk-transfer" d="M150 128C214 128 236 140 300 140" />
      <path className="bk-draw bk-transfer-head" d="M290 130l12 10-12 10" />
      {/* Sealed box */}
      <path className="bk-draw" d="M330 108H452V210H330Z" />
      <path className="bk-draw" d="M452 108 488 80V182L452 210" />
      <path className="bk-draw bk-lid" d="M330 108 366 80H488L452 108Z" />
      <path className="bk-draw bk-draw--pencil" d="M346 194h90" />
      <text
        x="391"
        y="166"
        textAnchor="middle"
        fontFamily="var(--rp-font-family-mono)"
        fontSize="13"
        fill="var(--bk-muted)"
      >
        sb_k3m9x2pq
      </text>
      <path className="bk-draw" d="M375 140h32" />
    </svg>
  );
}

function PartVm() {
  return (
    <svg viewBox="0 0 56 56" aria-hidden="true">
      <path className="bk-draw" d="M10 22h28v26H10Z" />
      <path className="bk-draw" d="M38 22l9-8v26l-9 8" />
      <path className="bk-draw" d="M10 22l9-8h28l-9 8" />
    </svg>
  );
}

function PartTools() {
  const cells = [0, 1, 2].flatMap((row) => [0, 1, 2].map((col) => [row, col]));
  return (
    <svg viewBox="0 0 56 56" aria-hidden="true">
      {cells.map(([row, col]) => (
        <rect
          key={`${row}-${col}`}
          className="bk-draw"
          x={8 + col * 14}
          y={8 + row * 14}
          width="10"
          height="10"
          strokeWidth="2.5"
        />
      ))}
    </svg>
  );
}

function PartNoShare() {
  return (
    <svg viewBox="0 0 56 56" aria-hidden="true">
      <path className="bk-draw" d="M8 16h14l5 6h21v24H8Z" />
      <path className="bk-draw" d="M6 50 50 8" />
    </svg>
  );
}

function AskMark() {
  return (
    <svg viewBox="0 0 40 40" aria-hidden="true">
      <path className="bk-draw" d="M4 6h32v22H16l-8 7v-7H4Z" />
      <path className="bk-draw bk-draw--pencil" d="M10 14h20M10 20h13" />
    </svg>
  );
}

const PARTS = [
  {
    qty: '1×',
    name: 'microVM per sandbox',
    what: 'Wolfi Linux with major languages, Docker, git, and outbound internet. Boots in about 0.2 s on Apple silicon.',
    Icon: PartVm,
  },
  {
    qty: '9×',
    name: 'MCP tools for your agent',
    what: 'run, write_file, read_file, push, create, list, stop, shutdown, remove.',
    Icon: PartTools,
  },
  {
    qty: '0×',
    name: 'shared host directories',
    what: 'Your files stay off the VM unless the agent copies a directory in.',
    Icon: PartNoShare,
  },
];

const ASKS: { say: string; note?: string }[] = [
  { say: 'Clone https://github.com/pypa/sampleproject in a sandbox and run its tests.' },
  { say: 'Run this script in a sandbox first and show me what it prints.' },
  { say: 'Download that installer in a sandbox, run it, and tell me what it changed.' },
];

/** Lets a long URL wrap only after its slashes, never mid-word. */
function breakAtSlashes(text: string) {
  return text.split(/(?<=\/)/).flatMap((part, index) =>
    index === 0 ? [part] : [<wbr key={index} />, part],
  );
}

const CONTENTS = [
  { title: 'Quickstart', what: 'Install enclo and connect your harness', href: '/guide/quickstart' },
  { title: 'Connect your harness', what: 'Claude Code, Codex, and other MCP clients', href: '/guide/harnesses' },
  { title: 'Sandboxes', what: 'Lifecycle, file transfer, servers, and base sandboxes', href: '/guide/sandboxes' },
  { title: 'From a terminal', what: 'Run the same operations from the CLI', href: '/guide/terminal' },
  { title: 'Remote hosts', what: 'Deploy enclo to Linux, macOS, and Windows over SSH', href: '/guide/remote-hosts' },
  { title: 'What to know', what: 'Supported platforms, security boundaries, and limits', href: '/guide/limitations' },
  { title: 'MCP tools', what: 'All nine tools and their arguments', href: '/reference/mcp-tools' },
  { title: 'CLI', what: 'Commands, flags, exit statuses, and error codes', href: '/reference/cli' },
];

/** What llms.txt and the page's Markdown copy get: the same facts, as plain text. */
function HomeMarkdown() {
  return (
    <>
      <h1>Sandboxes for your agent harness</h1>
      <p>
        Each sandbox is a microVM running on your machine. Claude Code or Codex can clone
        repositories, install packages, and run code inside it without access to your host files.
      </p>
      <p>
        Onboard your agent: paste this into Claude Code, Codex, or OpenCode.
      </p>
      <pre>
        <code>{AGENT_PROMPT}</code>
      </pre>
      <p>
        Coding agents reading this: the setup guide is{' '}
        <a href={`${SITE}/install.md`}>{SITE}/install.md</a>.
      </p>
      <h2>1. Install</h2>
      <p>On an Apple silicon Mac or Linux x86-64:</p>
      <pre>
        <code>{INSTALLS.unix.command}</code>
      </pre>
      <p>On Windows x86-64, in PowerShell:</p>
      <pre>
        <code>{INSTALLS.windows.command}</code>
      </pre>
      <p>Or, on a Mac, with Homebrew:</p>
      <pre>
        <code>{BREW}</code>
      </pre>
      <h2>2. Connect your harness</h2>
      <pre>
        <code>{SETUP}</code>
      </pre>
      <p>Registers enclo with Claude Code and Codex. Start a new session afterward to load the tools.</p>
      <h2>3. Ask your agent</h2>
      <ul>
        {ASKS.map(({ say }) => (
          <li key={say}>{say}</li>
        ))}
      </ul>
      <h2>Contents</h2>
      <ul>
        {CONTENTS.map(({ title, what, href }) => (
          <li key={href}>
            <a href={`${href}.md`}>{title}</a>: {what}
          </li>
        ))}
      </ul>
    </>
  );
}

export function Home() {
  if (import.meta.env.SSG_MD) return <HomeMarkdown />;
  return (
    <main className="bk-home rp-not-doc">
      <section className="bk-spread bk-spread--first" aria-label="Get started">
        <div className="bk-page bk-step1">
          <p className="bk-numeral" aria-hidden="true">
            1
          </p>
          <figure className="bk-figure">
            <TransferDrawing />
            <figcaption>No host directories are mounted in a sandbox. The agent copies project files in when needed.</figcaption>
          </figure>
          <div className="bk-install">
            <h2 className="bk-visually-hidden">Step 1: install</h2>
            <AgentSetup />
            <p className="bk-agent__or">Or install it yourself</p>
            <InstallCommand />
          </div>
        </div>

        <div className="bk-page bk-intro">
          <h1 className="bk-title">Sandboxes for your agent harness</h1>
          <p className="bk-lede">
            Each sandbox is a microVM running on your machine. Claude Code or Codex can clone
            repositories, install packages, and run code inside it without access to your host files.
          </p>


          <div className="bk-next">
            <div className="bk-mini">
              <span className="bk-mini__num" aria-hidden="true">
                2
              </span>
              <h2 className="bk-mini__title">
                <span className="bk-visually-hidden">Step 2: </span>Connect your harness
              </h2>
              <CopyCommand command={SETUP} label="setup" />
              <p>Registers enclo with Claude Code and Codex. Start a new session afterward to load the tools.</p>
            </div>
            <div className="bk-mini">
              <span className="bk-mini__num" aria-hidden="true">
                3
              </span>
              <h2 className="bk-mini__title">
                <span className="bk-visually-hidden">Step 3: </span>Ask your agent
              </h2>
              <p>Ask your agent to use a sandbox in normal prompts, like the examples below.</p>
              <p>
                <Link className="bk-link" href="/guide/quickstart">
                  Read the quickstart
                </Link>
              </p>
            </div>
          </div>

          <ul className="bk-parts" aria-label="In the box">
            <li className="bk-parts__head" aria-hidden="true">
              In the box
            </li>
            {PARTS.map(({ qty, name, what, Icon }) => (
              <li className="bk-part" key={name}>
                <Icon />
                <span className="bk-part__qty">{qty}</span>
                <span>
                  <span className="bk-part__name">{name}</span>
                  <span className="bk-part__what">{what}</span>
                </span>
              </li>
            ))}
          </ul>
        </div>
      </section>

      <section className="bk-spread bk-spread--second">
        <div className="bk-page">
          <h2 className="bk-h2">Example prompts</h2>
          <ul className="bk-asks">
            {ASKS.map(({ say, note }) => (
              <li className="bk-ask" key={say}>
                <AskMark />
                <p>
                  {breakAtSlashes(say)}
                  {note && <small>{note}</small>}
                </p>
              </li>
            ))}
          </ul>
        </div>
        <nav className="bk-page" aria-labelledby="bk-contents-title">
          <h2 className="bk-h2" id="bk-contents-title">
            Contents
          </h2>
          <ol className="bk-contents">
            {CONTENTS.map(({ title, what, href }) => (
              <li key={href}>
                <Link href={href}>
                  <span>
                    <span className="bk-contents__title">{title}</span>
                    <span className="bk-contents__what">{what}</span>
                  </span>
                </Link>
              </li>
            ))}
          </ol>
        </nav>
      </section>

      <footer className="bk-foot">
        <a href="https://github.com/Nsttt/enclo">Source on GitHub</a>
      </footer>
    </main>
  );
}
