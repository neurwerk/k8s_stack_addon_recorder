# neurwerk.base - Neurwerk Record Add-on

[neurwerk.record](app/) is a desktop application for recording, playing back and transcribing audio. This add-on connects it to [neurwerk.base](https://base.neurwerk.com/) for sign-in, service discovery and optional installer downloads.

## Stack

| Repository | Purpose |
| --- | --- |
| [Base](https://github.com/neurwerk/k8s_stack_base) | Shared platform charts and release packages. |
| [Studio](https://github.com/neurwerk/k8s_stack_studio) | Platform dashboard and API. |
| [Tooling](https://github.com/neurwerk/k8s_stack_tooling) | Setup automation, operational tools, and operations image. |
| [PII Engine](https://github.com/neurwerk/k8s_stack_pii_engine) | Personal-information detection and safety policies. |
| [Gateway Processor](https://github.com/neurwerk/k8s_stack_agentgateway_extproc) | Connects gateway traffic to the PII Engine. |
| [API Key Bridge](https://github.com/neurwerk/k8s_stack_keycloak_api_key_bridge) | Issues and validates API keys using Keycloak permissions. |
| [Keycloak Theme](https://github.com/neurwerk/k8s_stack_keycloak_theme) | Keycloak login and email themes. |

Neurwerk also maintains forks of [Docling Jobkit](https://github.com/neurwerk/external_docling-jobkit) and [LibreRegistration](https://github.com/neurwerk/external_libreregistration).

## Add-ons

Optional products are packaged separately from Base. See each repository's documentation and release manifest for availability and prerequisites.

| Repository | Purpose |
| --- | --- |
| [Dependency-Track](https://github.com/neurwerk/k8s_stack_addon_dependency_track) | Software inventory and dependency vulnerability tracking. |
| [Dify](https://github.com/neurwerk/k8s_stack_addon_dify) | Dify deployment and API/web customizations. |
| [Forgejo](https://github.com/neurwerk/k8s_stack_addon_forgejo) | Forgejo deployment and platform integration. |
| [LibreChat](https://github.com/neurwerk/k8s_stack_addon_librechat) | LibreChat deployment and platform integration. |
| [Neurwerk Record](https://github.com/neurwerk/k8s_stack_addon_recorder) | Desktop recording, playback, and transcription. **(this repository)** |
| [Open WebUI](https://github.com/neurwerk/k8s_stack_addon_open_webui) | Open WebUI deployment and platform integration. |
| [Pipecat](https://github.com/neurwerk/k8s_stack_addon_pipecat) | Self-hosted voice bots and browser UI with platform identity and AI gateway integration. |

## Examples

| Repository | Purpose |
| --- | --- |
| [Example Client](https://github.com/neurwerk/k8s_stack_client_example_com) | Example client settings and Flux deployment setup. |

## Documentation

See [Repository documentation](docs/README.md), the [release manifest](release/manifest.yaml), and [Shared developer documentation](https://github.com/neurwerk/docs_dev).

## Contributing and support

Use [GitHub Issues](https://github.com/neurwerk/k8s_stack_addon_recorder/issues) for reproducible bugs and focused feature requests. See the [local checks](docs/README.md#local-checks) before proposing changes.

## Security

Report suspected vulnerabilities privately to the maintainers. Keep security details out of public issues.

## Licensing

The repository has no top-level license. See [third-party notices](app/LICENSES/) for the bundled code they cover.
