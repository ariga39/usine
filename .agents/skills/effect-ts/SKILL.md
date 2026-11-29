---
name: effect-ts
description: Use this skill when setting up a repository that uses the Effect Typescript library.
---

# Step 1: Install effect

Use the users preferred package manager:

```
pnpm add effect@beta
```

If in a monorepo, install it as a dev dependency at the root, so you can access
the source code from `node_modules/effect/src`.

```
pnpm add -D effect@beta
```

Before writing Effect code, read `node_modules/effect/AGENTS.md`. Search
`node_modules/effect/src` for API details.
