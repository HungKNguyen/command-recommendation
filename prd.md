# Terminal Workflow Recommendation Engine — PRD

## Overview

Build a developer utility that improves terminal command recall and workflow efficiency by providing context-aware command recommendations directly inside existing shells.

The product focuses on a practical day-to-day developer problem:

> “I know I ran this command before in this project, but I can’t remember it.”

Instead of replacing the terminal, the system integrates seamlessly into existing shells using:

* shell plugins/hooks
* a lightweight local daemon
* local-first storage

The core functionality is:

* contextual command history retrieval
* intelligent reranking
* project-aware recommendations
* workflow-aware command suggestions

The system should support both:

* SQLite
* MongoDB

from the first MVP via a pluggable storage abstraction.

---

# Product Goals

## Primary Goal

Help developers quickly rediscover previously used commands within the context of a specific project/repository.

Example:

```bash id="vhw4uh"
# user edited docker-compose.yml earlier

docker ...
```

Suggested:

```bash id="4a6f2t"
docker compose up
docker compose build
docker compose logs -f
```

---

# Non-Goals

The MVP is NOT:

* a new terminal emulator
* a full TUI dashboard
* a cloud-first analytics platform
* an LLM chat assistant
* a semantic web search engine

---

# Core Problem Statement

Developers repeatedly forget:

* long commands
* repo-specific workflows
* debugging commands
* build/deploy sequences

Traditional shell history search:

* is global
* chronological
* text-match heavy
* weakly contextual

Current workflow:

```txt id="jlwmjlwm"
Ctrl-R
type partial command
scroll endlessly
or
Google / ask AI again
```

Desired workflow:

```txt id="o6nnho"
type partial intent
receive context-aware recommendations
```

---

# Product Vision

A lightweight workflow intelligence layer for terminals.

Long-term vision:

* workflow-aware recommendation
* project-aware ranking
* collaborative learning
* personalized command intelligence

---

# Architecture

## High-Level Architecture

```txt id="m5gr5s"
+----------------------+
| Shell Plugin/Hook    |
| (bash/zsh/fish)      |
+----------+-----------+
           |
           | local socket / IPC
           v
+----------------------+
| Recommendation       |
| Daemon               |
+----------+-----------+
           |
           +-------------------+
           |                   |
           v                   v
+----------------+   +----------------+
| SQLite Backend |   | Mongo Backend  |
+----------------+   +----------------+
```

---

# Why Plugin + Daemon

## Plugin Responsibilities

* capture shell events
* capture executed commands
* capture cwd/repo context
* render suggestions
* bind Ctrl-R or inline suggestion hooks

## Daemon Responsibilities

* maintain recommendation state
* reranking
* session analysis
* lightweight ML inference
* database access
* caching

This avoids:

```txt id="rcr3qi"
spawn node/python process on every keypress
```

which would cause unacceptable latency.

---

# MVP Features

## 1. Contextual History Search

Improve command retrieval by ranking commands higher when:

* executed in same repo
* executed in same directory
* frequently used
* recently used
* executed after similar commands

Example:

```txt id="q4mcb0"
repo: payments-api

User types:
kubectl
```

Prefer:

```txt id="nnq7wc"
kubectl logs payment-service
```

over unrelated Kubernetes commands.

---

## 2. Ctrl-R Integration

Enhanced history search replacing or augmenting:

```bash id="brc6mv"
Ctrl-R
```

Capabilities:

* fuzzy matching
* reranking
* repo-aware scoring
* recency/frequency weighting

---

## 3. Inline Suggestions (Stretch MVP)

Ghost-text suggestions while typing.

Example:

```bash id="rjlwmk"
git
```

Suggestion:

```bash id="6p94g8"
 commit -m
```

Inspired by:

* GitHub Copilot
* shell autosuggestion systems

---

## 4. Session Tracking

Track:

* command
* cwd
* git repo
* timestamp
* exit code
* shell session

Optional later:

* edited files
* git diff context

---

# Storage Design

## Storage Abstraction Layer

```ts id="x9ch0t"
interface HistoryStore {
  saveCommand(command: Command): Promise<void>

  searchCommands(
    query: SearchQuery
  ): Promise<Recommendation[]>

  getSessionHistory(
    sessionId: string
  ): Promise<Command[]>
}
```

---

# SQLite Backend

## Purpose

Primary local-first backend.

## Why SQLite

* zero setup
* single file
* fast local queries
* ideal for CLI tools

## Suggested Features

* FTS5 full-text search
* indexes on:

  * cwd
  * repo
  * timestamp
  * command prefix

---

# MongoDB Backend

## Purpose

Learning and experimentation backend.

Future-ready for:

* collaborative workflows
* shared telemetry
* vector search
* richer event documents

Relevant link:

* [MongoDB Atlas Vector Search](https://www.mongodb.com/products/platform/atlas-vector-search?utm_source=chatgpt.com)

## Example Document

```json id="8o4k18"
{
  "repo": "payments-api",
  "cwd": "/services/auth",
  "command": "docker compose up",
  "timestamp": "...",
  "session_id": "...",
  "exit_code": 0,
  "embedding": [...]
}
```

---

# Recommendation Engine

## Initial Ranking Signals

### Strong Signals

* same repo
* same directory
* command frequency
* command recency

### Medium Signals

* command sequence similarity
* previous command
* exit status
* session context

### Weak/Later Signals

* embeddings
* semantic similarity
* lightweight neural ranking

---

# Initial Recommendation Formula

Potential scoring:

```txt id="vc7n7y"
score =
  repo_weight +
  cwd_weight +
  recency_weight +
  frequency_weight +
  fuzzy_match_weight
```

---

# ML / Neural Network Scope

## MVP

Mostly heuristic reranking.

## Optional Exploration

Lightweight neural reranker:

* command embeddings
* sequence prediction
* next-command modeling

Possible approaches:

* Markov chains
* GRU/RNN
* tiny transformer
* pairwise ranking models

Important:
ML should enhance ranking, not dominate the architecture.

---

# Local Dataset Collection

Investigate ways to use the existing shell history as a kickstart for the project

---

# Prior Art / Existing Tools

---

## [Atuin](https://atuin.sh?utm_source=chatgpt.com)

Repository:

* [Atuin GitHub Repository](https://github.com/atuinsh/atuin?utm_source=chatgpt.com)

Features:

* shell history replacement
* SQLite-backed
* contextual search
* sync support
* session metadata

Notable:

* strong retrieval/search focus
* less workflow recommendation focus

---

## [McFly](https://github.com/cantino/mcfly?utm_source=chatgpt.com)

Repository:

* [McFly GitHub Repository](https://github.com/cantino/mcfly?utm_source=chatgpt.com)

Features:

* intelligent shell history search
* ranking-based retrieval
* context-aware scoring
* lightweight ML-inspired ranking

Closest conceptual prior art.

---

## [fzf](https://github.com/junegunn/fzf?utm_source=chatgpt.com)

Repository:

* [fzf GitHub Repository](https://github.com/junegunn/fzf?utm_source=chatgpt.com)

Features:

* fuzzy search
* shell integration
* Ctrl-R integration

Not recommendation-aware.

---

## [zoxide](https://github.com/ajeetdsouza/zoxide?utm_source=chatgpt.com)

Repository:

* [zoxide GitHub Repository](https://github.com/ajeetdsouza/zoxide?utm_source=chatgpt.com)

Features:

* smart directory jumping
* frequency + recency ranking

Interesting because it predicts navigation behavior.

---

## [The Fuck](https://github.com/nvbn/thefuck?utm_source=chatgpt.com)

Repository:

* [The Fuck GitHub Repository](https://github.com/nvbn/thefuck?utm_source=chatgpt.com)

Features:

* command correction
* heuristic recommendation

More correction-oriented than retrieval-oriented.

---

## Related Inspiration

### GitHub Copilot

Inline predictive UX inspiration.

### Language Server Protocol

Daemon/client architecture inspiration.

### Warp

Modern intelligent terminal UX inspiration.

---

# Suggested Tech Stack

## Possible Stack

### Daemon

* Go
  OR
* Rust

### Shell Plugin

* shell scripts
* zsh widgets
* bash hooks

### Storage

* SQLite
* MongoDB

### IPC

* UNIX socket

---

# Suggested MVP Milestones

## Phase 1

* shell command capture
* SQLite backend
* Ctrl-R reranking
* repo-aware scoring

## Phase 2

* MongoDB backend
* richer metadata
* session modeling

## Phase 3

* inline suggestions
* sequence recommendation
* lightweight ML reranking

## Phase 4

* collaborative workflows
* shared recommendation models
* cloud sync (optional)

---

# Success Metrics

## Functional

* user can recover commands faster
* recommendations are repo-relevant
* lower reliance on Google/AI for forgotten commands

## Technical

* sub-50ms suggestion latency
* minimal shell slowdown
* low memory overhead

---

# Key Differentiator

The project is NOT:

> “better grep for shell history”

The differentiator is:

* project-aware reranking
* workflow-aware recommendations
* contextual intelligence
* seamless integration into existing terminal workflows
