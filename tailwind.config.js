/** @type {import('tailwindcss').Config} */
export default {
  content: ["./index.html", "./src/**/*.{ts,tsx}"],
  theme: {
    extend: {
      fontFamily: {
        sans: ["Inter", "ui-sans-serif", "system-ui", "Segoe UI", "sans-serif"],
      },
      colors: {
        // VidST's own accent (record red), used for the primary action and live indicators.
        accent: {
          DEFAULT: "#e8355f",
          soft: "#f44870",
          deep: "#c42249",
        },
        // OBS Studio's Yami dark palette (frontend/data/themes/Yami.obt), which the studio
        // shell is modelled on: window/base/preview surfaces plus the grey ramp.
        obs: {
          window: "#1d1f26", // --grey7
          base: "#272a33", // --grey6
          surface: "#323540", // --grey5
          raised: "#3c404d", // --grey4
          border: "#464b59", // --grey3
          muted: "#5b6273", // --grey1
          preview: "#13141a", // --grey8
          text: "#e1e1e1", // --white2
          dim: "#969696", // --white5
          blue: "#284cb8", // --blue3
          green: "#37d247", // --green2
          yellow: "#e5af24", // --yellow2
          red: "#e33b57", // --red2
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
