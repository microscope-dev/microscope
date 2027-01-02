import { defineConfig } from "vitepress";

export default defineConfig({
  title: "microscope",
  description: "Debug and profile native programs on Linux and macOS",
  cleanUrls: true,
  lastUpdated: true,
  ignoreDeadLinks: false,

  vite: { clearScreen: false },
  head: [
    ["meta", { name: "theme-color", content: "#3157c8" }],
  ],
  themeConfig: {
    siteTitle: "microscope",
    search: { provider: "local" },
    nav: [
      { text: "Install", link: "/install" },
      { text: "Profiling", link: "/profiling" },
      { text: "Debugging", link: "/debugging" },
      { text: "CLI", link: "/cli" },
    ],
    sidebar: [
      {
        text: "Start",
        items: [
          { text: "Overview", link: "/" },
          { text: "Install & setup", link: "/install" },
        ],
      },
      {
        text: "Observe & benchmark",
        items: [
          { text: "Run & telemetry", link: "/run" },
          { text: "Profiling", link: "/profiling" },
          { text: "Benchmarking", link: "/benchmarking" },
          { text: "Web UI & terminal visuals", link: "/ui" },
        ],
      },
      {
        text: "Debug",
        items: [
          { text: "Debugging", link: "/debugging" },
          { text: "Languages & expressions", link: "/languages" },
          { text: "Editors", link: "/editors" },
        ],
      },
      {
        text: "Customize & reference",
        items: [
          { text: "Views & visualizers", link: "/views" },
          { text: "Configuration", link: "/configuration" },
          { text: "CLI reference", link: "/cli" },
        ],
      },
    ],
    socialLinks: [
      { icon: "github", link: "https://github.com/microscope-dev/microscope" },
    ],
    editLink: {
      pattern: "https://github.com/microscope-dev/microscope/edit/main/docs/:path",
      text: "Edit this page on GitHub",
    },
    outline: { level: [2, 3] },
    docFooter: {
      prev: "Previous",
      next: "Next",
    },
  },
  markdown: {
    lineNumbers: true,
    theme: { light: "github-light", dark: "github-dark" },
    config(markdown) {
      const renderFence = markdown.renderer.rules.fence;
      markdown.renderer.rules.fence = (tokens, index, options, env, self) => {
        const token = tokens[index];
        const info = token.info;
        const language = info.split(/\s+/, 1)[0];
        if (language.startsWith("microscope-")) {
          token.info = `text${info.slice(language.length)}`;
        }
        const rendered = renderFence!(tokens, index, options, env, self);
        token.info = info;
        return rendered;
      };
    },
  },
});
