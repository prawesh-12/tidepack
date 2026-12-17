# 0033. Take S3 credentials from the AWS CLI and the region from the bucket

- **Status:** Accepted
- **Date:** 2026-12-17

## Context
`s3://` remotes use `object_store`, which reads credentials only from `AWS_*` environment variables, a web identity token, container credentials and the EC2 instance role. It reads no `~/.aws` file and no profile. Its region defaults to `us-east-1`.

Most people set AWS up with the AWS CLI: `aws configure` writes `~/.aws/credentials`, and `aws login` and `aws sso login` keep short-lived sessions. A real test showed what a new user meets. With AWS set up that way, and the bucket outside `us-east-1`, every push failed with "the bucket request failed (internal)". The guide also claimed the config files were read.

## Options considered
| Option | For | Against |
|---|---|---|
| Keep environment only, fix the docs | No change | Each user exports keys by hand, again whenever a session expires; the region trap stays |
| Parse `~/.aws/credentials` and `~/.aws/config` ourselves | No subprocess | Covers static keys only, not `aws login`, SSO, `credential_process` or assumed roles; a second parser of AWS formats to maintain |
| Add the AWS SDK's `aws-config` crate | Every AWS source, maintained by AWS | A large dependency tree for one feature |
| Ask the AWS CLI with `aws configure export-credentials --format process` | Every source the CLI supports; no new dependency; it is the AWS-documented bridge for tools that take plain keys | Needs AWS CLI v2.9 or later; about half a second at connect |

## Decision
When the environment names no credential source, Tidepack runs `aws configure export-credentials --format process` once per command and uses the keys it prints. They arrive over a pipe and stay in memory: never in argv, the environment, logs or `Debug`. The CLI's stderr is discarded. With no CLI, or no credentials there, `object_store`'s own chain (the EC2 instance role) runs as before.

When neither `AWS_REGION` nor `AWS_DEFAULT_REGION` is set and no custom endpoint is in use, Tidepack asks S3 for the bucket's region with `object_store`'s `resolve_bucket_region`, an unauthenticated `HEAD` on the bucket. A bucket S3 says doesn't exist is reported as such.

Bucket errors get their own reason code, `bucket_access`, with a hint that names `aws sts get-caller-identity`.

## Consequences
- A machine where `aws s3 ls` works can use an `s3://` remote with no extra settings, including after `aws login` or `aws sso login`.
- Environment variables still win, so CI and MinIO setups behave as before.
- The `HEAD` tells S3 the bucket name before any signed request, which the signed request tells it anyway.
- Keys fetched from the CLI are not refreshed during one command. A session that expires partway fails that command, and the next run fetches fresh keys.
