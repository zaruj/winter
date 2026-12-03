# winter

Desktop app: Rust core + Tauri v2 GUI (SvelteKit, Tailwind CSS, shadcn-svelte).

## Features

- **Kubernetes**: pick a context from your kubeconfig, tick namespaces, then browse (from a
  sidebar grouped into Cluster, Workloads, Network, Storage and Config)
  deployments, pods, services, ingresses, PVCs, config maps and secrets (names, types and key
  counts only; never values) and nodes. Lists load in pages and show rows as they arrive, then
  stay live: pods and everything else update as the cluster changes (a watch, as in
  `kubectl get -w`), with no refresh needed. Open a node for its conditions, capacity, taints,
  labels and pods (on one screen, no scrolling), with live usage cards (CPU, memory, pods, disk,
  network rate, processes, from the kubelet every 5 s) and its busiest pods. The Pods list shows
  each pod's CPU and memory when the cluster runs metrics-server. Port forward pods and services
  to localhost (`f`; a service picks a ready pod for each connection), and open ingresses in the
  browser (`o`). Follow pods'
  logs and open shells in them (`kubectl exec -it`, bash if present, else sh) in tabs docked
  below the list. Press `:` to open
  any other kind the cluster serves (nodes, statefulsets, jobs, CRDs, ...) by name or short
  name, as in k9s; it shows the same columns as `kubectl get`.
- **Terminal**: your login shell in tabs, with the font and colours of Terminal.app's default
  profile. Shells keep running when you leave the page.
- **AWS**: pick a profile from `~/.aws` (access keys, SSO, assumed roles and credential
  processes all work, as with the AWS CLI) and a region, then list EC2 instances, EKS clusters,
  S3 buckets, EBS volumes, RDS databases, MSK clusters, VPCs, security groups, load balancers
  (application, network, gateway and classic) and Route 53 zones. Press `:` to jump to a
  service or region by name, and `d` (or `Enter`) for the selected resource's details beside
  the list: an instance's status checks, AMI and volumes, a security group's rules, a load
  balancer's listeners and target health, a VPC's subnets and NAT gateways, a zone's records,
  MSK bootstrap brokers, RDS and EKS settings, S3 versioning, encryption and public access. **Cost overview** shows this month
  against last, the month-end forecast, daily spend and the top services; it calls Cost
  Explorer (about USD 0.03 a load, billed by AWS), so it loads only when opened. Profiles
  opened recently come first. On Route 53, `Enter` lists a zone's records and `f` draws where a
  record leads: alias or CNAME → load balancer → listeners and rules → target groups →
  instances, IPs or Lambda functions, following an NLB into the ALB behind it and plain
  addresses to the instance or interface that owns them (in the page's region). What is not in
  the profile's own account (a load balancer, a hosted zone, a public address) is looked for in
  the accounts of every other profile in `~/.aws/config`, one profile per account; such nodes
  carry the account, and profiles that cannot sign in are listed as not searched. Read-only.
  **Network Explorer** (under Networking, or `:netx`) searches the VPCs, subnets, security groups,
  load balancers (ALB, NLB, gateway, classic), target groups and internet and NAT gateways of
  every account (one profile per account) in the page's region, by name, ID, CIDR, DNS name,
  profile or account; each result shows the account it is in. `Enter` draws where it leads, as the
  Route 53 flow does: a load balancer's listeners, rules, target groups and targets (followed into
  load balancers behind them); a VPC's gateways, load balancers and subnets; a subnet's routes and
  what is in it; what uses a security group. In any flow graph, `s` **simulates** traffic from a
  source IP (and optionally a port, host and path): it checks the load balancer's scheme,
  listener ports, listener rules in order, security groups (inbound, and the load balancer's
  outbound to targets), network ACLs, instance state and target health hop by hop, with the
  address each target sees (an ALB's own; the client's through an NLB with client IP
  preservation). The path taken is lit, possible paths (a rule tests a host or path not given)
  are amber, and where it stops is red with the reason. Return traffic and prefix lists are not
  checked (a hop that needs a prefix list shows as not sure).
- **GitHub Actions**: sign in with a token (from the GitHub CLI, `GH_TOKEN`, or one you paste,
  kept in the macOS Keychain), pick a repository, then follow its workflow runs, each run's
  jobs and steps, and job logs. Runs in progress update by themselves. Read-only.
- State (recent AWS profiles and GitHub repositories) is kept in `~/.config/winter/state.json`;
  no secrets go there.
- **Argo CD** (in a cluster that runs it): the GitOps group in the sidebar, or `:apps`, lists
  every Application with sync, health, last sync and revision, live; an app of apps shows its
  apps nested under it. `s` syncs the selected app after a confirm (prune, dry run), and for an
  app of apps can then sync every app it manages, level by level, once the parent finishes. It
  sets the Application's `operation` (as `kubectl`-based syncs do), so only permission to patch
  Applications is needed, not an Argo CD login. The sync shows as initiated by `winter`.
- SSH, Azure, Google Cloud, Cloudflare, Akamai, GitLab, Jenkins: not built yet.

Dark by default; the sun button on the home page switches to light (remembered).

## Keyboard

Press `?` in the app for this list.

| Where | Keys |
| --- | --- |
| Everywhere | `Esc` back (outside the terminal), `⌘[` back, `?` help |
| Home | `k` Kubernetes, `t` Terminal, `a` AWS, `g` GitHub, `/` search, arrows + `Enter` |
| Clusters | type to search, `↑` `↓` or `Ctrl+K` `Ctrl+J` move, `Enter` open, `Esc` clear search |
| Cluster | `:` any resource (`:sts`, `:crd`, `:po argocd`, `:svc all`) or a namespace to filter by without leaving the tab (`:argocd`, `:ns argocd`), `j` `k` move, `g` `G` top/bottom, `Tab` switch `j` `k` between the sidebar and the list, `1`–`9` tabs (`9` Nodes), `[` `]` previous/next in the sidebar, `Space` tick namespace, `Enter` open namespace or node details, `d` details / `y` YAML of the selected item beside the list (`J` `K` scroll, `x` Secret values, `Esc` close), `0` all namespaces, `l` pod logs (docked below), `L` show and focus / hide logs and shells, `⌘J` switch between list and dock, `f` port forward a pod or service to localhost, `F` running forwards (`o` open, `x` stop), `o` open an ingress in the browser, `s` pod shell (docked below) or Argo CD sync (`p` prune, `d` dry run, `c` its apps too, `Enter`), `/` filter, `r` refresh |
| Node details | `j` `k` move in the node's pods (paged to fit), `l` or `Enter` logs, `s` shell, `r` refresh, `Esc` back to the nodes |
| Shell (docked) | keys go to the shell, `⌘J` back to the list, `⌘W` or `exit` closes the tab |
| Logs (focused) | `j` `k` scroll, `u` `d` page, `g` `G` top/bottom, `[` `]` switch log, `x` or `⌘W` close, `s` shell, `Esc` back to the list |
| AWS | type to search profiles, `Enter` open, `:` service or region (`:eks`, `:alb us-east-1`), `d` or `Enter` details beside the list (`J` `K` scroll), on Route 53 `Enter` a zone's records and `f` a record's flow graph (`h` `j` `k` `l` move, `r` trace again, `Esc` back), `1`–`9` services, `[` `]` switch, `j` `k` move, `Tab` switch `j` `k` between the sidebar and the list, `/` filter, `r` refresh (on Cost overview only the cost) |
| GitHub | type to search repositories (or `owner/name`), `Enter` open, `[` `]` workflows, `Enter` run's jobs and steps, `Enter` on a job its log, `o` open on GitHub, `j` `k` move, `/` filter, `r` refresh |
| Terminal | `⌘T` new tab, `⌘W` close tab, `⌘1`–`⌘9` switch, `⌘[` leave (`Esc` goes to the shell) |

## Layout

| Path | What it is |
| --- | --- |
| `crates/winter-core` | Application logic. Plain Rust, no Tauri dependency. |
| `src-tauri` | Tauri shell. Commands only forward to `winter-core`. |
| `src` | Svelte UI: `src/routes/{k8s,terminal,aws,github}`, shared code in `src/lib`. Shortcuts: `src/lib/keys.svelte.ts`. |

To add a feature: write it in `winter-core`, expose it in `src-tauri/src/commands.rs`, register it in
`src-tauri/src/lib.rs`, then add a typed wrapper (e.g. `src/lib/k8s/api.ts`).

Long lists stream: the command takes a Tauri `Channel`, sends each page as it arrives and returns
the total. In the UI, `ResourceList` appends pages, or keeps current rows on screen until a reload
finishes.

## Requirements

Node 22.17+, stable Rust, and the [Tauri prerequisites](https://v2.tauri.app/start/prerequisites/).

## Commands

```sh
npm install
npm run tauri dev                  # run the app
npm run tauri build                # production bundle
npm run check                      # type-check the UI
cargo test --workspace             # test Rust
WINTER_TEST_CONTEXT=<context> cargo test -p winter-core --test live_cluster -- --ignored
                                   # test against a real cluster: lists, watches, reads logs;
                                   # creates and deletes ConfigMap default/winter-watch-test;
                                   # with WINTER_TEST_POD=<ns>/<pod> also runs `echo` in that pod
WINTER_TEST_AWS_PROFILE=<profile> cargo test -p winter-core --test live_aws -- --ignored
                                   # test against a real AWS account (read-only calls)
                                   # WINTER_TEST_AWS_COST=1 also loads the cost overview (billed)
cargo test -p winter-core --test live_github -- --ignored
                                   # reads a public repository's Actions, no token needed
cargo clippy --workspace --all-targets
npx shadcn-svelte@latest add dialog   # add a UI component
```
