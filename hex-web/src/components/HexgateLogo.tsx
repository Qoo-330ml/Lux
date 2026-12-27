export function HexgateLogo({ className = "h-4.5 w-4.5" }: { className?: string }) {
  return (
    <svg
      viewBox="0 0 24 24"
      fill="none"
      className={className}
      aria-hidden="true"
    >
      <path
        d="M12 2.2 20.4 7.1v9.8L12 21.8 3.6 16.9V7.1L12 2.2Z"
        stroke="currentColor"
        strokeWidth="1.65"
      />
      <path
        d="M8.8 8.5v7M15.2 8.5v7M8.8 12h6.4"
        stroke="currentColor"
        strokeWidth="1.65"
        strokeLinecap="square"
      />
    </svg>
  )
}
