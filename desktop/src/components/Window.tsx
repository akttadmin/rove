import type { ReactNode } from "react";

// The site's terminal-window frame: traffic dots, a mono title, actions.
export function Window({ title, children, actions, bar, className, style, dots = true }: {
  title?: ReactNode;
  children: ReactNode;
  actions?: ReactNode;
  bar?: ReactNode;
  className?: string;
  style?: React.CSSProperties;
  dots?: boolean;
}) {
  return (
    <section className={`window ${className ?? ""}`} style={style}>
      <header className="window-bar">
        {dots && (
          <span className="window-dots" aria-hidden>
            <i />
            <i />
            <i />
          </span>
        )}
        {title && <span className="window-title">{title}</span>}
        {bar}
        {actions && <span className="window-actions">{actions}</span>}
      </header>
      <div className="window-body">{children}</div>
    </section>
  );
}
