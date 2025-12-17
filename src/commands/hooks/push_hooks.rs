use crate::commands::git_handlers::CommandHooksContext;
use crate::commands::upgrade;
use crate::config;
use crate::config::PushAction;
use crate::git::cli_parser::{is_dry_run, ParsedGitInvocation};
use crate::git::repository::{find_repository, exec_git, Repository};
use crate::git::sync_authorship::push_authorship_notes;
use crate::utils::debug_log;
use std::process::Command;

pub fn push_pre_command_hook(
    parsed_args: &ParsedGitInvocation,
    repository: &Repository,
) -> Option<std::thread::JoinHandle<()>> {
    upgrade::maybe_schedule_background_update_check();

    // Early returns for cases where we shouldn't push authorship notes
    if is_dry_run(&parsed_args.command_args)
        || parsed_args
            .command_args
            .iter()
            .any(|a| a == "-d" || a == "--delete")
        || parsed_args.command_args.iter().any(|a| a == "--mirror")
    {
        return None;
    }

    let remotes = repository.remotes().ok();
    let remote_names: Vec<String> = remotes
        .as_ref()
        .map(|r| {
            (0..r.len())
                .filter_map(|i| r.get(i).map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();

    // Push authorship refs to the appropriate remote
    let positional_remote = extract_remote_from_push_args(&parsed_args.command_args, &remote_names);

    let specified_remote = positional_remote.or_else(|| {
        parsed_args
            .command_args
            .iter()
            .find(|a| remote_names.iter().any(|r| r == *a))
            .cloned()
    });

    let remote = specified_remote
        .or_else(|| repository.upstream_remote().ok().flatten())
        .or_else(|| repository.get_default_remote().ok().flatten());

    if let Some(remote) = remote {
        debug_log(&format!(
            "started pushing authorship notes to remote: {}",
            remote
        ));
        // Clone what we need for the background thread
        let global_args = repository.global_args_for_exec();

        crate::observability::spawn_background_flush();

        // Spawn background thread to push authorship notes in parallel with main push
        Some(std::thread::spawn(move || {
            // Recreate repository in the background thread
            if let Ok(repo) = find_repository(&global_args) {
                if let Err(e) = push_authorship_notes(&repo, &remote) {
                    debug_log(&format!("authorship push failed: {}", e));
                }
            } else {
                debug_log("failed to open repository for authorship push");
            }
        }))
    } else {
        // No remotes configured; skip silently
        debug_log("no remotes found for authorship push; skipping");
        None
    }
}

pub fn push_post_command_hook(
    repository: &Repository,
    parsed_args: &ParsedGitInvocation,
    exit_status: std::process::ExitStatus,
    command_hooks_context: &mut CommandHooksContext,
) {
    // Always wait for the authorship push thread to complete if it was started,
    // regardless of whether the main push succeeded or failed.
    // This ensures proper cleanup of the background thread.
    if let Some(handle) = command_hooks_context.push_authorship_handle.take() {
        let _ = handle.join();
    }

    // Only run additional push actions on successful pushes
    if !exit_status.success() {
        return;
    }

    if should_skip_custom_actions(parsed_args) {
        return;
    }

    let actions = config::Config::get().push_actions();
    if actions.is_empty() {
        return;
    }

    if let Some(context) = build_push_action_context(repository, parsed_args) {
        run_push_actions(actions, &context);
    } else {
        debug_log("push actions configured but push context could not be determined; skipping");
    }
}

fn extract_remote_from_push_args(args: &[String], known_remotes: &[String]) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--" {
            return args.get(i + 1).cloned();
        }
        if arg.starts_with('-') {
            if let Some((flag, value)) = is_push_option_with_inline_value(arg) {
                if flag == "--repo" {
                    return Some(value.to_string());
                }
                i += 1;
                continue;
            }

            if option_consumes_separate_value(arg.as_str()) {
                if arg == "--repo" {
                    return args.get(i + 1).cloned();
                }
                i += 2;
                continue;
            }

            i += 1;
            continue;
        }
        return Some(arg.clone());
    }

    known_remotes
        .iter()
        .find(|r| args.iter().any(|arg| arg == *r))
        .cloned()
}

fn is_push_option_with_inline_value(arg: &str) -> Option<(&str, &str)> {
    if let Some((flag, value)) = arg.split_once('=') {
        Some((flag, value))
    } else if (arg.starts_with("-C") || arg.starts_with("-c")) && arg.len() > 2 {
        // Treat -C<path> or -c<name>=<value> as inline values
        let flag = &arg[..2];
        let value = &arg[2..];
        Some((flag, value))
    } else {
        None
    }
}

fn option_consumes_separate_value(arg: &str) -> bool {
    matches!(
        arg,
        "--repo" | "--receive-pack" | "--exec" | "-o" | "--push-option" | "-c" | "-C"
    )
}

struct PushActionContext {
    workdir: std::path::PathBuf,
    remote: String,
    local_branch: String,
    remote_branch: String,
}

fn should_skip_custom_actions(parsed_args: &ParsedGitInvocation) -> bool {
    is_dry_run(&parsed_args.command_args)
        || parsed_args
            .command_args
            .iter()
            .any(|a| a == "-d" || a == "--delete" || a == "--mirror")
}

fn build_push_action_context(
    repository: &Repository,
    parsed_args: &ParsedGitInvocation,
) -> Option<PushActionContext> {
    let workdir = repository.workdir().ok()?;
    let remote_names = repository.remotes().ok().unwrap_or_default();
    let remote =
        select_remote_for_push(parsed_args, repository, &remote_names)?;

    let refspecs =
        collect_refspecs(&parsed_args.command_args, Some(remote.as_str()), &remote_names);

    let (local_branch, remote_branch) =
        determine_push_branches(repository, &refspecs, Some(remote.as_str()))?;

    Some(PushActionContext {
        workdir,
        remote,
        local_branch,
        remote_branch,
    })
}

fn select_remote_for_push(
    parsed_args: &ParsedGitInvocation,
    repository: &Repository,
    remote_names: &[String],
) -> Option<String> {
    extract_remote_from_push_args(&parsed_args.command_args, remote_names)
        .or_else(|| repository.upstream_remote().ok().flatten())
        .or_else(|| repository.get_default_remote().ok().flatten())
}

fn collect_refspecs(
    args: &[String],
    remote: Option<&str>,
    known_remotes: &[String],
) -> Vec<String> {
    let mut refspecs = Vec::new();
    let mut i = 0;
    let mut remote_consumed = false;

    while i < args.len() {
        let arg = &args[i];
        if arg == "--" {
            refspecs.extend(args.iter().skip(i + 1).cloned());
            break;
        }

        if arg.starts_with('-') {
            if let Some((_flag, _value)) = is_push_option_with_inline_value(arg) {
                i += 1;
                continue;
            }

            if option_consumes_separate_value(arg.as_str()) {
                i += 2;
                continue;
            }

            i += 1;
            continue;
        }

        if !remote_consumed {
            if let Some(remote_name) = remote {
                if arg == remote_name {
                    remote_consumed = true;
                    i += 1;
                    continue;
                }
            } else if known_remotes.iter().any(|r| r == arg) {
                remote_consumed = true;
                i += 1;
                continue;
            }
        }

        refspecs.push(arg.clone());
        i += 1;
    }

    refspecs
}

fn determine_push_branches(
    repository: &Repository,
    refspecs: &[String],
    remote: Option<&str>,
) -> Option<(String, String)> {
    for refspec in refspecs {
        if let Some((local_branch, remote_branch)) =
            parse_refspec_branches(repository, refspec, remote)
        {
            return Some((local_branch, remote_branch));
        }
    }

    let local_branch = current_branch_name(repository)?;
    let remote_branch = upstream_branch_name(repository, &local_branch, remote)
        .unwrap_or_else(|| local_branch.clone());

    Some((local_branch, remote_branch))
}

fn parse_refspec_branches(
    repository: &Repository,
    refspec: &str,
    remote: Option<&str>,
) -> Option<(String, String)> {
    let trimmed = refspec.trim().trim_start_matches('+');
    let (source, dest) = match trimmed.split_once(':') {
        Some((src, dst)) => {
            let src_opt = if src.is_empty() { None } else { Some(src) };
            (src_opt, Some(dst))
        }
        None => (Some(trimmed), None),
    };

    let source = source?;
    let local_branch = resolve_ref_to_branch(repository, source, remote)?;

    let remote_branch = match dest {
        Some(dst) if !dst.is_empty() => resolve_ref_to_branch(repository, dst, remote)
            .unwrap_or_else(|| normalize_branch_name(dst, remote)),
        _ => local_branch.clone(),
    };

    Some((local_branch, remote_branch))
}

fn current_branch_name(repository: &Repository) -> Option<String> {
    let mut args = repository.global_args_for_exec();
    args.push("rev-parse".to_string());
    args.push("--abbrev-ref".to_string());
    args.push("HEAD".to_string());

    exec_git(&args)
        .ok()
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|name| !name.is_empty() && name != "HEAD")
}

fn upstream_branch_name(
    repository: &Repository,
    local_branch: &str,
    remote: Option<&str>,
) -> Option<String> {
    let key = format!("branch.{}.merge", local_branch);
    repository
        .config_get_str(&key)
        .ok()
        .flatten()
        .map(|raw| normalize_branch_name(&raw, remote))
        .filter(|name| !name.is_empty())
}

fn resolve_ref_to_branch(
    repository: &Repository,
    reference: &str,
    remote: Option<&str>,
) -> Option<String> {
    let mut args = repository.global_args_for_exec();
    args.push("rev-parse".to_string());
    args.push("--abbrev-ref".to_string());
    args.push(reference.to_string());

    exec_git(&args)
        .ok()
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|name| !name.is_empty() && name != "HEAD")
        .map(|name| normalize_branch_name(&name, remote))
}

fn normalize_branch_name(name: &str, remote: Option<&str>) -> String {
    if let Some(stripped) = name.strip_prefix("refs/heads/") {
        return stripped.to_string();
    }

    if let Some(stripped) = name.strip_prefix("refs/remotes/") {
        if let Some((remote_name, rest)) = stripped.split_once('/') {
            if Some(remote_name) == remote {
                return rest.to_string();
            }
            return rest.to_string();
        }
        return stripped.to_string();
    }

    if let Some(remote_name) = remote {
        let prefix = format!("{}/", remote_name);
        if let Some(stripped) = name.strip_prefix(&prefix) {
            return stripped.to_string();
        }
    }

    name.to_string()
}

fn run_push_actions(actions: &[PushAction], context: &PushActionContext) {
    let workdir_str = context.workdir.to_string_lossy().to_string();

    for action in actions {
        if action.command.trim().is_empty() {
            continue;
        }

        let mut cmd = if cfg!(windows) {
            let mut command = Command::new("cmd");
            command.arg("/C").arg(&action.command);
            command
        } else {
            let mut command = Command::new("sh");
            command.arg("-c").arg(&action.command);
            command
        };

        cmd.current_dir(&context.workdir);
        cmd.env("GIT_AI_PUSH_DIR", &workdir_str);
        cmd.env("GIT_AI_PUSH_LOCAL_BRANCH", &context.local_branch);
        cmd.env("GIT_AI_PUSH_REMOTE_BRANCH", &context.remote_branch);
        cmd.env("GIT_AI_PUSH_REMOTE", &context.remote);

        match cmd.status() {
            Ok(status) => {
                if !status.success() {
                    debug_log(&format!(
                        "push action '{}' exited with status {:?}",
                        action.command,
                        status.code()
                    ));
                }
            }
            Err(err) => {
                debug_log(&format!(
                    "failed to run push action '{}': {}",
                    action.command, err
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::cli_parser::parse_git_cli_args;
    use crate::git::find_repository_in_path;
    use std::fs;
    use tempfile::TempDir;

    fn run_git(dir: &std::path::Path, args: &[&str]) {
        let status = Command::new(config::Config::get().git_cmd())
            .args(args)
            .current_dir(dir)
            .status()
            .expect("failed to spawn git");
        assert!(status.success(), "git command failed: {:?}", args);
    }

    #[test]
    fn build_context_without_refspec_uses_upstream() {
        let tmp = TempDir::new().expect("tempdir");
        run_git(tmp.path(), &["init"]);
        run_git(tmp.path(), &["checkout", "-b", "main"]);

        fs::write(tmp.path().join("file.txt"), "hello").unwrap();
        run_git(tmp.path(), &["add", "file.txt"]);
        run_git(tmp.path(), &["commit", "-m", "init"]);

        run_git(
            tmp.path(),
            &["remote", "add", "origin", "https://example.com/remote.git"],
        );
        run_git(
            tmp.path(),
            &["config", "branch.main.remote", "origin"],
        );
        run_git(
            tmp.path(),
            &["config", "branch.main.merge", "refs/heads/main"],
        );

        let repo = find_repository_in_path(tmp.path().to_str().unwrap()).unwrap();
        let parsed = parse_git_cli_args(&vec!["push".into()]);

        let context = build_push_action_context(&repo, &parsed).expect("context");
        assert_eq!(context.remote, "origin");
        assert_eq!(context.local_branch, "main");
        assert_eq!(context.remote_branch, "main");
        assert_eq!(context.workdir, tmp.path());
    }

    #[test]
    fn build_context_from_refspec() {
        let tmp = TempDir::new().expect("tempdir");
        run_git(tmp.path(), &["init"]);
        run_git(tmp.path(), &["checkout", "-b", "feature"]);
        fs::write(tmp.path().join("file.txt"), "hello").unwrap();
        run_git(tmp.path(), &["add", "file.txt"]);
        run_git(tmp.path(), &["commit", "-m", "init"]);

        run_git(
            tmp.path(),
            &["remote", "add", "origin", "https://example.com/remote.git"],
        );

        let repo = find_repository_in_path(tmp.path().to_str().unwrap()).unwrap();
        let parsed =
            parse_git_cli_args(&vec!["push".into(), "origin".into(), "feature:prod".into()]);

        let context = build_push_action_context(&repo, &parsed).expect("context");
        assert_eq!(context.remote, "origin");
        assert_eq!(context.local_branch, "feature");
        assert_eq!(context.remote_branch, "prod");
    }

    #[cfg(not(windows))]
    #[test]
    fn push_actions_receive_context_env() {
        let tmp = TempDir::new().expect("tempdir");
        let output_path = tmp.path().join("out.txt");
        let context = PushActionContext {
            workdir: tmp.path().to_path_buf(),
            remote: "origin".to_string(),
            local_branch: "main".to_string(),
            remote_branch: "main".to_string(),
        };

        let command = format!(
            "echo \"$GIT_AI_PUSH_DIR|$GIT_AI_PUSH_LOCAL_BRANCH|$GIT_AI_PUSH_REMOTE_BRANCH|$GIT_AI_PUSH_REMOTE\" > {}",
            output_path.display()
        );

        let actions = vec![PushAction { command }];
        run_push_actions(&actions, &context);

        let contents = fs::read_to_string(&output_path).expect("read output");
        assert_eq!(
            contents.trim(),
            format!(
                "{}|main|main|origin",
                context.workdir.to_string_lossy()
            )
        );
    }
}
