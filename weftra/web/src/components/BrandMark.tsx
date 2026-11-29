/** The Weftra mark: two linked blocks (a source node feeding a target node). */
export function BrandMark({ size = 24 }: { size?: number }) {
  return (
    <svg width={size} height={size} viewBox="0 0 32 32" aria-hidden="true">
      <rect x="2" y="4" width="11" height="11" rx="3" fill="var(--accent)" />
      <rect x="19" y="17" width="11" height="11" rx="3" fill="none" stroke="var(--accent)" strokeWidth="2.5" />
      <path d="M13 9.5h3.5a4 4 0 0 1 4 4V17" fill="none" stroke="var(--accent)" strokeWidth="2.5" strokeLinecap="round" />
    </svg>
  );
}
