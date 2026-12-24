# Contributing to Spooled Backend

Thank you for your interest in contributing to Spooled Backend! This document provides guidelines and information for contributors.

## Code of Conduct

By participating in this project, you agree to abide by our [Code of Conduct](CODE_OF_CONDUCT.md).

## How to Contribute

### Reporting Bugs

1. Check if the bug has already been reported in [Issues](https://github.com/spooled-cloud/spooled-backend/issues)
2. If not, create a new issue using the bug report template
3. Include as much detail as possible: version, environment, steps to reproduce

### Suggesting Features

1. Check existing issues and discussions for similar suggestions
2. Create a new issue using the feature request template
3. Explain the use case and why it would benefit others

### Submitting Code

#### Prerequisites

- Rust 1.96 or later
- Docker with Compose v2 (PostgreSQL, PgBouncer and Redis run in containers)

#### Setup

This is the same local development path as the README ("Local Development") and the Quick Start Guide.

```bash
# Clone the repository
git clone https://github.com/spooled-cloud/spooled-backend.git
cd spooled-backend

# Local settings (RUST_ENV=development, console email, URLs matching docker-compose.yml)
cp .env.example .env

# PostgreSQL on localhost:5433, PgBouncer on localhost:6432, Redis on localhost:6379
docker compose up -d --wait postgres redis pgbouncer

# Run the server (reads .env; migrations apply automatically)
cargo run

# In another terminal
curl http://localhost:8080/health

# Run tests (integration tests start their own containers; Docker must be running)
cargo test
```

Host port taken? Start Compose with `POSTGRES_HOST_PORT`, `PGBOUNCER_HOST_PORT` or `REDIS_HOST_PORT` set and change the matching URL in `.env`.

#### Development Workflow

1. **Fork** the repository
2. **Create a branch** for your changes:
   ```bash
   git checkout -b feature/your-feature-name
   # or
   git checkout -b fix/your-bug-fix
   ```
3. **Make your changes** following our coding standards
4. **Write tests** for new functionality
5. **Run the test suite**:
   ```bash
   cargo nextest run --all-features --no-fail-fast
   cargo clippy --lib --bins -- -D warnings -A dead_code -A unused_imports
   cargo fmt --all -- --check
   ```
6. **Commit** with a clear message:
   ```bash
   git commit -m "feat: add new feature X"
   # or
   git commit -m "fix: resolve issue with Y"
   ```
7. **Push** to your fork and create a Pull Request

### Commit Message Format

We follow [Conventional Commits](https://www.conventionalcommits.org/):

```
<type>(<scope>): <description>

[optional body]

[optional footer]
```

**Types:**
- `feat`: New feature
- `fix`: Bug fix
- `docs`: Documentation changes
- `style`: Code style changes (formatting, etc.)
- `refactor`: Code changes that neither fix bugs nor add features
- `perf`: Performance improvements
- `test`: Adding or updating tests
- `chore`: Maintenance tasks
- `ci`: CI/CD changes

**Examples:**
```
feat(api): add bulk job creation endpoint
fix(queue): resolve race condition in job dequeue
docs: update API usage guide
test(auth): add tests for JWT refresh flow
```

## Coding Standards

### Rust Style

- Follow the [Rust API Guidelines](https://rust-lang.github.io/api-guidelines/)
- Use `cargo fmt` for formatting
- Use `cargo clippy` for linting
- Write documentation for public APIs

### Code Organization

```
src/
├── api/          # REST API handlers and routing (Axum)
├── cache/        # Redis caching
├── config/       # Configuration
├── db/           # Database operations
├── error/        # Error types
├── grpc/         # gRPC service (Tonic)
│   ├── auth.rs       # API key authentication interceptor
│   ├── convert.rs    # Protobuf ↔ DB model conversions
│   ├── server.rs     # Server bootstrap, health, reflection
│   └── services/     # QueueService, WorkerService implementations
├── models/       # Data models
├── observability/# Metrics and tracing
├── queue/        # Queue management
├── scheduler/    # Cron scheduling
├── webhook/      # Webhook delivery
└── worker/       # Worker implementation

proto/
└── spooled.proto     # Protocol Buffer definitions (source for tonic-build)
```

### gRPC Development

When modifying the gRPC API:

1. Update `proto/spooled.proto` with your changes
2. Run `cargo build` to regenerate Rust code via `tonic-build`
3. Update the service implementation in `src/grpc/services/`
4. Update conversion functions in `src/grpc/convert.rs` if adding new types
5. Test with `grpcurl`:
   ```bash
   grpcurl -plaintext localhost:50051 list
   grpcurl -plaintext -H "x-api-key: sp_test_xxx" \
     -d '{"queue_name":"test"}' \
     localhost:50051 spooled.v1.QueueService/Enqueue
   ```

### Testing

- Write unit tests for new functions
- Write integration tests for API endpoints (REST and gRPC)
- Test edge cases and error conditions
- Aim for meaningful coverage, not just high numbers

```bash
# Run the CI-equivalent suite (requires cargo-nextest)
cargo nextest run --all-features --no-fail-fast

# Or run tests with Cargo
cargo test --all-features

# Run specific test
cargo test test_name

# Run with output
cargo test -- --nocapture

# Run integration tests only
cargo test --all-features --test '*'
```

> **`--all-features` matters.** Most files in `tests/` are gated behind the
> `docker-tests` feature, and `default = []`. A plain `cargo test` therefore
> compiles a small fraction of the suite and can report success while leaving the
> integration tests unbuilt.

#### Running without Docker

By default the integration tests start throwaway PostgreSQL and Redis containers
via `testcontainers`, which needs a working Docker engine. When Docker is
unavailable — and that tends to be exactly when you most want to run the suite —
point the harness at services you already have:

```bash
TEST_DATABASE_URL="postgres://$USER@localhost:5432/postgres" \
TEST_REDIS_URL="redis://127.0.0.1:6379" \
cargo test --all-features
```

`TEST_DATABASE_URL` must point at a server the suite may **create databases on**,
not at the database to use. Each `TestDatabase` creates its own uniquely-named
database there, runs the full migration set against it, and drops it afterwards,
so tests stay isolated from each other and from anything already on that server.
Both paths run identical tests; the containerised one pins PostgreSQL 16, so
prefer it when you are checking version-sensitive behaviour.

### Documentation

- Add doc comments to public APIs
- Update README if adding new features
- Update OpenAPI spec for API changes
- Include examples in documentation

## Pull Request Process

1. Ensure all tests pass
2. Update documentation as needed
3. Add entry to CHANGELOG.md (if applicable)
4. Request review from maintainers
5. Address review feedback
6. Squash commits if requested

### PR Checklist

- [ ] Tests added/updated
- [ ] Documentation updated
- [ ] CHANGELOG.md updated (for user-facing changes)
- [ ] No new warnings from `cargo clippy`
- [ ] Code formatted with `cargo fmt`

## Release Process

Before tagging, update `Cargo.toml`, the root `spooled-backend` entry in `Cargo.lock`, and `CHANGELOG.md`, then follow the [release and deployment evidence checklist](docs/guides/deployment.md#release-and-deployment-evidence-checklist). The release tag must be `v` plus the Cargo version.

```bash
RELEASE_VERSION=0.1.98
RELEASE_TAG="v${RELEASE_VERSION}"
# Commit the synchronized manifest, lockfile, changelog, and intended release changes first.
git push origin main
# Wait until CI is green on that commit, then:
git tag "${RELEASE_TAG}"
git push origin "${RELEASE_TAG}"
```

The tag-triggered workflow refuses a commit that CI has not passed, verifies Cargo manifest/lock identity, builds and publishes multi-architecture GHCR images, and creates a GitHub Release. Artifact publication is not production deployment.

## Getting Help

- Open a [Discussion](https://github.com/spooled-cloud/spooled-backend/discussions)
- Check existing issues and PRs
- Read the [documentation](docs/)

## License

By contributing, you agree that your contributions will be licensed under the Apache License 2.0.
