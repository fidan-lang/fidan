"""Exercise real workflow run bodies with hostile env data, no credentials/tools.

PyYAML 6.0.3 and PowerShell 7 required. No build/sign/publish step can succeed:
only invalid versions/identifiers are supplied, and the child environment is
explicitly populated from non-credential OS variables plus synthetic inputs.
"""
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest
import yaml

REPO = Path(__file__).resolve().parents[2]

class ExecutableInputTests(unittest.TestCase):
    def test_auto_assign_runs_as_metadata_only_for_issues_and_fork_pull_requests(self):
        workflow = REPO / ".github/workflows/auto-assign.yaml"
        document = yaml.load(workflow.read_text(encoding="utf-8"), Loader=yaml.BaseLoader)
        self.assertEqual(document["on"], {
            "issues": {"types": ["opened"]},
            "pull_request_target": {"types": ["opened"]},
        })
        self.assertEqual(document["permissions"], {})
        job, = document["jobs"].values()
        self.assertNotIn("if", job)
        self.assertNotIn("uses", job)
        self.assertEqual(job["permissions"], {"issues": "write"})
        step, = job["steps"]
        self.assertNotIn("uses", step)
        self.assertEqual(step["env"], {
            "GH_TOKEN": "${{ github.token }}",
            "ITEM_NUMBER": "${{ github.event.issue.number || github.event.pull_request.number }}",
            "ASSIGNEE": "AppSolves",
        })
        self.assertNotIn("${{", step["run"])

        bash = shutil.which("bash")
        self.assertIsNotNone(bash, "Bash required to test the metadata step")
        stub = (
            'gh() { printf "%s\\n" "$@" >&2; '
            'printf "%s\\n" "$RETURNED_ASSIGNEES"; return "$API_EXIT"; }\n'
        )
        for number, returned, api_exit, succeeds in (
            ("29", "AppSolves", 0, True),
            ("30", "appsolves", 0, True),
            ("31", "another-user", 0, False),
            ("32", "", 1, False),
            ("0", "AppSolves", 0, False),
            ("not-a-number", "AppSolves", 0, False),
        ):
            with self.subTest(number=number, returned=returned):
                result = subprocess.run(
                    [bash, "--noprofile", "--norc", "-eo", "pipefail", "-c", stub + step["run"]],
                    env={
                        "PATH": os.defpath,
                        "GITHUB_REPOSITORY": "fidan-lang/fidan",
                        "ITEM_NUMBER": number,
                        "ASSIGNEE": step["env"]["ASSIGNEE"],
                        "RETURNED_ASSIGNEES": returned,
                        "API_EXIT": str(api_exit),
                    },
                    check=False, capture_output=True, text=True, timeout=10,
                )
                self.assertEqual(result.returncode == 0, succeeds)
                if number in {"0", "not-a-number"}:
                    self.assertEqual(result.stderr, "Expected a positive issue or pull request number.\n")
                    continue
                self.assertEqual(result.stderr.splitlines()[:7], [
                    "api", "--method", "POST", f"repos/fidan-lang/fidan/issues/{number}/assignees",
                    "--field", "assignees[]=AppSolves", "--jq",
                ])
                self.assertIn(".assignees[].login", result.stderr.splitlines())
                if not succeeds and api_exit == 0:
                    self.assertIn("GitHub did not add the configured assignee.", result.stderr)

    def test_regular_ci_runs_the_actual_cranelift_sweep_on_intel_macos(self):
        document = yaml.safe_load((REPO / ".github/workflows/ci.yaml").read_text(encoding="utf-8"))
        job = document["jobs"]["test"]
        self.assertIn("macos-15-intel", job["strategy"]["matrix"]["os"])
        steps = job["steps"]
        sweep = next(step for step in steps if step.get("name") == "Cranelift AOT example regressions")
        self.assertIn("test_examples_aot.ps1 -Backend cranelift", sweep["run"])
        self.assertNotIn("continue-on-error", sweep)
        self.assertLess(next(i for i,s in enumerate(steps) if s.get("name") == "Build"), steps.index(sweep))

    def test_installed_helper_job_executes_opt_in_cli_llvm_integrations(self):
        document = yaml.safe_load((REPO / ".github/workflows/llvm-toolchain-build.yaml").read_text(encoding="utf-8"))
        steps = document["jobs"]["build-llvm-toolchain"]["steps"]
        case = next(step for step in steps if step.get("name") == "Helper-dependent CLI LLVM integration cases")
        self.assertEqual(case["env"]["FIDAN_REQUIRE_LLVM"], "1")
        self.assertIn("--test dal_registry --locked -- --ignored", case["run"])
        install = next(step for step in steps if step.get("name") == "Install packaged LLVM toolchain into validation FIDAN_HOME")
        self.assertLess(steps.index(install), steps.index(case))
        self.assertEqual(case["if"], "inputs.validate")

    def test_large_toolchain_uses_runner_scratch_instead_of_os_tmpfs(self):
        document = yaml.safe_load((REPO / ".github/workflows/llvm-toolchain-build.yaml").read_text(encoding="utf-8"))
        step = next(step for job in document["jobs"].values() for step in job.get("steps", []) if step.get("name") == "Package LLVM toolchain artifact")
        self.assertEqual(step["env"]["TMPDIR"], "${{ runner.temp }}")

    def test_real_release_run_bodies_treat_inputs_as_data(self):
        pwsh = shutil.which("pwsh")
        self.assertIsNotNone(pwsh, "PowerShell 7 required")
        cases = (
            ("release-distribution.yaml", "Package release artifact", "WF_INPUTS_VERSION", "SemVer", {"WF_GITHUB_EVENT_NAME": "workflow_dispatch", "WF_GITHUB_REF_NAME": "main"}),
            ("release-distribution.yaml", "Package release artifact", "WF_GITHUB_REF_NAME", "SemVer", {"WF_GITHUB_EVENT_NAME": "push"}),
            ("llvm-toolchain-build.yaml", "Resolve LLVM source metadata", "WF_INPUTS_LLVM_TOOL_VERSION", "SemVer", {}),
            ("ai-analysis-toolchain-build.yaml", "Resolve helper version", "WF_INPUTS_TOOL_VERSION", "SemVer", {}),
            ("toolchain-bundle-publish.yaml", "Validate artifact identifiers before download", "ARTIFACT_PATTERN", "Unsafe release artifact", {"BUNDLE_ARTIFACT_NAME": "valid-bundle"}),
        )
        (REPO / "target").mkdir(exist_ok=True)
        with tempfile.TemporaryDirectory(prefix="workflow-inputs-", dir=REPO / "target") as tmp:
            scratch = Path(tmp)
            marker = scratch / "INJECTED"
            payloads = ('1.0.0"; New-Item -ItemType File -Path \"' + str(marker) + '\"; #',
                        '$(New-Item -ItemType File -Path \"' + str(marker) + '\")',
                        "1.0.0\nFORGED_OUTPUT=1", "../../outside")
            for workflow, step_name, variable, diagnostic, values in cases:
                document = yaml.safe_load((REPO / ".github/workflows" / workflow).read_text(encoding="utf-8"))
                step = next(step for job in document["jobs"].values() for step in job.get("steps", []) if step.get("name") == step_name)
                script = scratch / "step.ps1"
                script.write_text("$ErrorActionPreference = 'Stop'\n" + step["run"], encoding="utf-8")
                for payload in payloads:
                    with self.subTest(workflow=workflow, variable=variable, payload=payload):
                        env = {name: os.environ[name] for name in ("SystemRoot", "WINDIR", "PATH") if name in os.environ}
                        env.update(values)
                        env[variable] = ("v" if variable == "WF_GITHUB_REF_NAME" else "") + payload
                        env["GITHUB_OUTPUT"] = str(scratch / "output")
                        env["TEMP"] = str(scratch)
                        env["TMP"] = str(scratch)
                        result = subprocess.run([pwsh, "-NoProfile", "-NonInteractive", "-File", str(script)], cwd=REPO, env=env,
                                                stdin=subprocess.DEVNULL, capture_output=True, text=True, encoding="utf-8", timeout=20)
                        self.assertNotEqual(result.returncode, 0)
                        self.assertIn(diagnostic, result.stderr)
                        self.assertFalse(marker.exists(), "Input was executed as shell source")
                        self.assertFalse((scratch / "output").exists(), "Invalid data reached workflow outputs")

if __name__ == "__main__":
    unittest.main()
