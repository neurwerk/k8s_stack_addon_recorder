# Neurwerk Record add-on

The desktop application captures audio, saves recordings and supports transcription. The Kubernetes packages provide sign-in, service discovery and optional installer downloads.

- [Desktop application](../app/): [recording](../app/src/clip.rs), [transcription](../app/src/transcription.rs) and the [user interface](../app/ui/).
- [Release manifest](../release/manifest.yaml): required platform versions, deployment order, client inputs and identity approvals.
- [Chart values](../charts/neurwerk-record/values.yaml): organization details, gateway address and download settings.
- [Desktop packages](../.github/workflows/desktop-packages.yml): how the installers are built.

## Configuration

The [identity chart](../charts/neurwerk-record/identity/) supplies settings for desktop sign-in and for the optional download service. The desktop client uses a loopback callback. Enabling downloads requires a separate identity approval, a package version, a storage claim and an access role.

Check the [discovery settings](../charts/neurwerk-record/templates/discovery.yaml) independently of the [download service](../charts/neurwerk-record/templates/downloads.yaml). Downloads are disabled by default.

## Local checks

From the repository root, run `make check BASE_REPO=/path/to/base` with the Base checkout selected by [CI](../.github/workflows/ci.yml). The [Makefile](../Makefile) checks the tooling, deployment packages, charts with downloads on and off, and desktop builds with and without direct transcription.
