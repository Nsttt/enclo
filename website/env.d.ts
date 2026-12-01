// Flags Rspress defines at build time.
interface ImportMetaEnv {
  readonly SSG_MD?: boolean;
}

interface ImportMeta {
  readonly env: ImportMetaEnv;
}

declare module '*.css';
