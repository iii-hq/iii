# GitHub Actions access to AWS

The AWS roles GitHub Actions uses for iii.dev, and what they rely on.

| Workflow | Role | What it may do |
| --- | --- | --- |
| `tf-plan.yml`, on a pull request | `iii-infra-github-tf-plan` | Read this module's resources and its state |
| `tf-apply.yml`, on a merge to `main` | `iii-website-prod-github-tf-apply` | Also change them, except IAM |
| `deploy-website.yml` | `iii-website-prod-github-deploy` | Upload the site and invalidate the cache |

`iam_github_policies.tf` lists every action of the first two.

## Changing IAM

The apply role cannot write IAM: it could otherwise give itself administrator
access. When a change touches an `aws_iam_*` resource, `tf-apply.yml` stops
before applying anything. A person with administrator access applies it from the
reviewed branch, before the merge:

```bash
cd infra/terraform/website
export AWS_PROFILE=motia-prod
terraform init
export TF_VAR_alarm_email="$(aws sns list-subscriptions-by-topic \
  --topic-arn "$(terraform output -raw sns_alarms_topic_arn)" \
  --query 'Subscriptions[0].Endpoint' --output text)"
terraform plan -out=tfplan   # read it: only the change you expect
terraform apply tfplan
```

After the merge, `tf-apply.yml` finds nothing left to change.

A resource of a new kind, or another CloudFront distribution, needs its actions
added to `iam_github_policies.tf` the same way first.

## GitHub settings this relies on

The roles trust an environment by name and check nothing else, so the
environment has to say who may use it:

- `iii-website-prod-tf-apply`: `main` only, required reviewers, no self-review,
  and no administrator bypass.
- `iii-website-prod`: `main` only.
