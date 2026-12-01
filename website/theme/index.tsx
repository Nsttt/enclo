import '@fontsource-variable/archivo';
import '@fontsource-variable/jetbrains-mono';
import './index.css';

import {
  Layout as OriginalLayout,
  getCustomMDXComponent,
} from '@rspress/core/theme-original';
import { Children, type ComponentProps, type ReactNode } from 'react';

export * from '@rspress/core/theme-original';

const STEP = /^(\d+)\.\s+(.*)$/s;

/**
 * A heading written as "1. Install" is a booklet step: its numeral moves
 * into the margin column and the text keeps the rest. The outline and the
 * anchor still use the heading as written.
 */
function splitStep(children: ReactNode): { step?: string; children: ReactNode } {
  let step: string | undefined;
  const out = Children.map(children, (child) => {
    if (step === undefined && typeof child === 'string') {
      const match = STEP.exec(child);
      if (match) {
        step = match[1];
        return match[2];
      }
    }
    return child;
  });
  return { step, children: out };
}

const mdx = getCustomMDXComponent();
const BaseH2 = mdx.h2 as (props: ComponentProps<'h2'>) => ReactNode;

function H2({ children, className, ...rest }: ComponentProps<'h2'>) {
  if (import.meta.env.SSG_MD) {
    return <BaseH2 className={className} {...rest}>{children}</BaseH2>;
  }
  const { step, children: text } = splitStep(children);
  if (step === undefined) {
    return <BaseH2 className={className} {...rest}>{children}</BaseH2>;
  }
  return (
    <BaseH2 className={['bk-step', className].filter(Boolean).join(' ')} {...rest}>
      <span className="bk-step__num" aria-hidden="true">
        {step}
      </span>
      <span className="bk-visually-hidden">{step}. </span>
      {text}
    </BaseH2>
  );
}

export function Layout() {
  return <OriginalLayout components={{ h2: H2 }} />;
}
