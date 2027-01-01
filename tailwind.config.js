/** @type {import('tailwindcss').Config} */
export default {
  content: ["./index.html", "./src/**/*.{ts,tsx}"],
  theme: {
    extend: {
      fontFamily: {
        sans: ["Inter", "ui-sans-serif", "system-ui", "Segoe UI", "sans-serif"],
      },
      colors: {
        // Every token below resolves through a CSS variable, so switching the theme on <html>
        // re-skins the whole app without a single component knowing about it.
        accent: {
          DEFAULT: "rgb(var(--obs-red) / <alpha-value>)",
          soft: "rgb(var(--obs-red) / <alpha-value>)",
          deep: "rgb(var(--obs-red) / <alpha-value>)",
        },
        obs: {
          window: "rgb(var(--c-window) / <alpha-value>)",
          base: "rgb(var(--c-base) / <alpha-value>)",
          surface: "rgb(var(--c-surface) / <alpha-value>)",
          raised: "rgb(var(--c-raised) / <alpha-value>)",
          border: "rgb(var(--c-border) / <alpha-value>)",
          muted: "rgb(var(--c-muted) / <alpha-value>)",
          preview: "rgb(var(--c-preview) / <alpha-value>)",
          text: "rgb(var(--c-text) / <alpha-value>)",
          dim: "rgb(var(--c-dim) / <alpha-value>)",
          blue: "rgb(var(--obs-blue) / <alpha-value>)",
          green: "rgb(var(--obs-green) / <alpha-value>)",
          yellow: "rgb(var(--obs-yellow) / <alpha-value>)",
          red: "rgb(var(--obs-red) / <alpha-value>)",
        },
      },
      boxShadow: {
        dock: "0 1px 0 rgba(255,255,255,0.03) inset",
        canvas: "0 0 0 1px rgba(0,0,0,0.6) inset, 0 18px 50px -24px rgba(0,0,0,0.95)",
      },
      keyframes: {
        "rec-pulse": {
          "0%, 100%": { opacity: "1", transform: "scale(1)" },
          "50%": { opacity: "0.5", transform: "scale(0.85)" },
        },
        "slide-in": {
          from: { opacity: "0", transform: "translateY(6px)" },
          to: { opacity: "1", transform: "translateY(0)" },
        },
      },
      animation: {
        "rec-pulse": "rec-pulse 1.6s ease-in-out infinite",
        "slide-in": "slide-in 0.2s ease-out both",
      },
    },
  },
  plugins: [],
};
