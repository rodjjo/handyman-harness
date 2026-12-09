// The application mark: **Handyman Harness**.
//
// The same art as `public/favicon.svg` (the browser tab), drawn inline so the header shows the
// identical shape without a second request.
//
// A **worker holding a hammer**: a bust (head, neck, shoulders) rather than a full figure, because
// at 16px legs and an arm turn to mush while a bust plus a tool still reads as someone who works
// with their hands. The hammer is *cut out* of the figure with a mask — negative space keeps it at
// full contrast on the accent plate, where a white tool on a white figure would simply merge — held
// across the chest at 45°, handle low-left, head up-right, entirely inside the torso so the cut
// never breaks the silhouette. Its head carries a flat face and a shorter rounded peen, which is
// what says "hammer" rather than "mallet" at tab size. See the SVG for the verified geometry.

/** The mounting plate: the accent gradient, shared by the tab icon and this inline mark. */
function Plate({ id }) {
  return (
    <defs>
      <linearGradient id={id} x1="0" y1="0" x2="0.35" y2="1">
        <stop offset="0" stopColor="#63b0ff" />
        <stop offset="1" stopColor="#2f6fd0" />
      </linearGradient>
    </defs>
  );
}

export default function BrandMark({ size = 22, title = 'Handyman Harness' }) {
  return (
    <svg
      className="brand-mark"
      width={size}
      height={size}
      viewBox="0 0 64 64"
      role="img"
      aria-label={title}
      focusable="false"
      data-mark="worker"
    >
      <Plate id="brand-mark-plate" />
      <defs>
        {/* The hammer as a hole in the figure (see the favicon for the numbers). */}
        <mask id="brand-mark-grip">
          <rect width="64" height="64" fill="#fff" />
          <g transform="translate(32 41) rotate(45)" fill="#000">
            <rect x="-6" y="-10" width="12" height="7" rx="1.8" />
            <rect x="-8" y="-9" width="2" height="5" rx="1" />
            <rect x="-2.5" y="-3" width="5" height="15" rx="2.5" />
          </g>
        </mask>
      </defs>
      <rect width="64" height="64" rx="14" fill="url(#brand-mark-plate)" />
      <g mask="url(#brand-mark-grip)" fill="#fff">
        <circle cx="32" cy="17" r="7" />
        <rect x="29.5" y="21.5" width="5" height="7" />
        <rect x="17" y="27" width="30" height="27" rx="9" />
      </g>
    </svg>
  );
}
