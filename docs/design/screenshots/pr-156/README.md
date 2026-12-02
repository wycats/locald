# PR #156 screenshots

Visual record for https://github.com/wycats/locald/pull/156, merged as 495a1348a0687c5e49cb41eb18b93aedb66a6850.

Captured from the accepted production dashboard build using the isolated sample-data fixture. The production dashboard source matches the merged commit. Availability images are retained from the final accepted preview; service selection, monitoring and failure details were captured on December 1, 2026. These are fixture screenshots, not evidence of an installed rollout.

- service-logs.png: service selection preserves the checkout and scopes inline logs.
- monitoring.png: two services with the same name in different checkouts, with an explicit return to the project.
- failure-details.png: missing-executable repair guidance, expanded diagnostic and folded repeated output.
- availability-on.png: current health separate from the keep-available setting.
- availability-off.png: explanation of a temporary Resume request.
- availability-paused.png: explicit Pause takes precedence, with the saved setting read-only.

The archive branch exists to retain these images for PR links. It is not a product-source change or a release.
