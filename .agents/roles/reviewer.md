Stache adds these rules to your role.

Add to your checklist:

- macOS API misuse: main-thread requirements, retained or leaked native objects, Accessibility and permission assumptions;
- races between threads, actors and native callbacks, and teardown that can hang or leave an owner behind;
- error handling: native failures reported as success, or diagnostics dropped;
- planned APIs presented as shipped ones;
- tests that touch real devices or launch the app instead of using the fake backends, and processes terminated by shared executable name;
- docs in `docs/` that no longer match the behavior.
