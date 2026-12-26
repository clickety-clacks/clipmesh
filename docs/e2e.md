# Running a ClipMesh journey

CI builds the journey harnesses for each push and pull request. The
`clipmesh-journeys` Actions artifact contains the entry script and a source
archive for each journey. Each archive comes from the exact commit recorded
in its `org-e2e/inputs/revision` file.

| Journey | Shared runner | Component |
| --- | --- | --- |
| `hub` | Linux | Hub and wire protocol |
| `linux-agent` | Linux | Linux desktop agent |
| `deployment` | Linux | Deployment and enrollment |
| `macos-agent` | macOS | Mac desktop agent |
| `ios` | macOS | iPhone simulator |
| `ipados` | macOS | iPad simulator |

From a checkout, build one harness and submit it to the organization's shared
runner. Set `ORG_E2E_RUNNER` to the path of the Ops `org-e2e` script.

```sh
scripts/build-e2e-harnesses /tmp/clipmesh-harnesses --journey hub
python3 "$ORG_E2E_RUNNER" run /tmp/clipmesh-harnesses/hub linux
```

With the Ops tool configured, setup also initializes the shared runner scaffold
for each selected journey. CI packages the portable inputs on its hosted runner.
Use a new output directory for each build. Omit `--journey` to build all six
harnesses. To run a CI-built harness, unpack the Actions artifact and pass the
desired journey directory and platform to the same runner command. Building
the harness packages its inputs. The runner's exit status reports the journey
result.
