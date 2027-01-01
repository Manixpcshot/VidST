/** @type {import('tailwindcss').Config} */
export default {
  content: ["./index.html", "./src/**/*.{ts,tsx}"],
  theme: {
    extend: {
      fontFamily: {
        sans: ["Inter", "ui-sans-serif", "system-ui", "Segoe UI", "sans-serif"],
      },
      colors: {
        ink: {
          950: "#07080c",
          900: "#0b0d13",
          850: "#10131b",
          800: "#161a24",
          700: "#1f2431",
          600: "#2b3140",
          500: "#3a4152",
          400: "#596176",
          300: "#8b93a7",
          200: "#b9c0cf",
          100: "#e3e7ef",
        },
        accent: {
          DEFAULT: "#e8355f",
          soft: "#f44870",
          deep: "#c42249",
        },
      },
      boxShadow: {
        panel: "0 1px 0 rgba(255,255,255,0.04) inset, 0 12px 40px -18px rgba(0,0,0,0.9)",
        glow: "0 0 0 1px rgba(232,53,95,0.35), 0 8px 30px -10px rgba(232,53,95,0.55)",
      },
      keyframes: {
        "rec-pulse": {
          "0%, 100%": { opacity: "1", transform: "scale(1)" },
          "50%": { opacity: "0.55", transform: "scale(0.88)" },
        },
        "slide-in": {
          from: { opacity: "0", transform: "translateY(6px)" },
          to: { opacity: "1", transform: "translateY(0)" },
        },
      },
      animation: {
        "rec-pulse": "rec-pulse 1.6s ease-in-out infinite",
        "slide-in": "slide-in 0.22s ease-out both",
      },
    },
  },
  plugins: [],
};
