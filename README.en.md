# Codex Switch

[简体中文](./README.md)

Codex Switch is a local desktop tool for managing multiple Codex subscription accounts and switching between subscription accounts and OpenAI-compatible API mode with one click. It runs on Windows and macOS.

![Codex Switch home screen](./docs/images/home.png)

## Download

Download the latest version from [GitHub Releases](https://github.com/wen495033653/codex-switch/releases); later versions can be installed from inside the app. See the [code signing policy](./CODE_SIGNING.md) for release signing details.

## Features

- **Accounts**: add accounts with OAuth, a `refresh_token`, or a JSON file; see quota, subscription expiry and refresh time; scheduled refresh, import and export.
- **API mode**: keep several OpenAI-compatible API profiles, normalize the Base URL automatically, test the connection, and switch to and from subscription accounts with one click.
- **Session sync**: subscription mode and API mode share one session list, so earlier conversations stay usable after switching.
- **Session manager**: browse and preview local sessions; archive, permanently delete, import and export them.
- **Usage statistics**: token usage per account and API profile, with an estimated cost; the Bills page lists every request with its token breakdown and the price of each part.
- **Codex proxy** lets the default Codex app, Chrome extension and Computer Use share a local HTTP/HTTPS proxy. While running, Codex Switch restores missing tool proxy settings after updates and preserves custom proxies. Badges reflect saved settings. Running tools may require a Codex restart.
- **Also**: in-app updates, light and dark themes, Chinese and English UI, start at login, a support entry.

**Quota reset alerts**  While running, the app checks [public announcements](https://www.gpt-pool.com/resets/) every five minutes. If the request fails or the data is stale, it checks the [backup feed](https://gpt-pool.com/resets/) once. This applies only to announcements and leaves API requests unchanged. When Codex announces an extra reset, the Accounts page shows the expected time in Beijing time and the app sends one desktop notification per announcement. Your account may refresh at a different time.

All account data and settings stay on your device. The announcement check sends no account details.

## Contributing

The project is built with Tauri 2, React and Rust.

```bash
npm ci
npm run dev
```

Requirements, project layout and the pull request flow are in [CONTRIBUTING.md](./CONTRIBUTING.md) (Chinese). Issues and pull requests are welcome.

## License

[MIT](./LICENSE)
