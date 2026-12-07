//! `tidepack verify [--read-data] [--rebuild-index]`.

use anyhow::{Context as _, Result};
use serde_json::{Value, json};
use tidepack_store::{
    Problem, RebuildReport, RefsSource, VerifyOptions, VerifyReport, rebuild_index, verify,
};

use crate::cli::VerifyArgs;
use crate::context::Context;
use crate::exit::Hinted;
use crate::output::{self, Out};

pub fn run(context: &Context, args: VerifyArgs) -> Result<()> {
    let out = &context.out;
    // The rebuild must run before the store is opened: opening needs a
    // readable meta.db.
    let rebuilt = if args.rebuild_index {
        let (dirs, repo_id) = context.store_location()?;
        let identities = context.unlock_identities_readonly()?;
        let report =
            rebuild_index(&dirs, repo_id, &identities).context("cannot rebuild the index")?;
        print_rebuild(out, &report);
        Some(report)
    } else {
        None
    };

    let opened = context.open()?;
    let report = verify(
        opened.engine.store(),
        VerifyOptions {
            read_data: args.read_data,
        },
    )?;
    print_report(out, &report);

    let mut json = report_json(&report);
    if let Some(rebuilt) = &rebuilt {
        json["rebuild"] = rebuild_json(rebuilt);
    }
    json["ok"] = json!(report.is_ok());
    out.json(&json);

    if report.is_ok() {
        return Ok(());
    }
    let count = report
        .problems
        .iter()
        .filter(|problem| !problem.is_informational())
        .count();
    Err(Hinted::corrupt(
        format!(
            "the store has {count} problem{}",
            if count == 1 { "" } else { "s" }
        ),
        "copy the store folder before repairing. If only the index is wrong, \
         `tidepack verify --rebuild-index` rebuilds it from the packs; damaged packs \
         must come back from another copy of the store",
    ))
}

fn print_rebuild(out: &Out, report: &RebuildReport) {
    match &report.backup {
        Some(path) => out.line(format!(
            "old index kept at {}",
            output::path(path.as_os_str().as_encoded_bytes())
        )),
        None => out.line("no old index found"),
    }
    out.line(format!(
        "rebuilt the index from {} packs: {} objects, {} snapshots",
        report.packs, report.objects, report.snapshots
    ));
    for (pack, reason) in &report.skipped_packs {
        out.warn(format!("left out pack {pack}: {reason}"));
    }
    if report.config_defaulted {
        out.warn("the repository settings were lost; default chunk sizes are used (only dedupe is affected)");
    }
    if report.dropped_refs > 0 {
        out.warn(format!(
            "{} refs in the old index did not open and were dropped",
            report.dropped_refs
        ));
    }
    match &report.refs {
        RefsSource::Copied { refs } => out.line(format!("refs: {refs} copied from the old index")),
        RefsSource::Heads { main, recovered } => {
            out.line("refs: the old index was unreadable; rebuilt from the newest snapshots");
            if let Some(main) = main {
                out.line(format!("  main -> {}", output::short(main)));
            }
            for (name, id) in recovered {
                out.line(format!("  {} -> {}", name.as_str(), output::short(id)));
            }
        }
    }
}

fn print_report(out: &Out, report: &VerifyReport) {
    out.line(format!(
        "checked {} packs, {} objects, {} snapshots, {} trees, {} refs",
        report.packs, report.objects, report.snapshots, report.trees, report.refs
    ));
    for problem in &report.problems {
        out.line(format!("{:<15} {}", problem.kind(), describe(problem)));
    }
    if report.is_ok() {
        out.line("ok");
    }
}

fn describe(problem: &Problem) -> String {
    match problem {
        Problem::CorruptPack { pack, reason } => format!("pack {pack}: {reason}"),
        Problem::CorruptObject { pack, id, reason } => match pack {
            Some(pack) => format!("object {id} in pack {pack}: {reason}"),
            None => format!("object {id}: {reason}"),
        },
        Problem::MissingObject { id, needed_by } => match needed_by {
            Some(snapshot) => format!(
                "object {id}, needed by snapshot {}",
                output::short(snapshot)
            ),
            None => format!("object {id}"),
        },
        Problem::IndexMismatch { pack, detail } => format!("pack {pack}: {detail}"),
        Problem::TamperedRef { hidden, reason } => {
            format!("ref {}: {reason}", hidden.get(..12).unwrap_or(hidden))
        }
        Problem::OrphanPack { pack } => {
            format!("pack {pack} (left by an interrupted write; harmless, gc removes it)")
        }
        Problem::StaleTmp { path } => format!("{} (left by an interrupted write)", path.display()),
    }
}

fn problem_json(problem: &Problem) -> Value {
    let mut value = match problem {
        Problem::CorruptPack { pack, reason } => json!({ "pack": pack, "reason": reason }),
        Problem::CorruptObject { pack, id, reason } => {
            json!({ "pack": pack, "id": id.to_string(), "reason": reason })
        }
        Problem::MissingObject { id, needed_by } => json!({
            "id": id.to_string(),
            "needed_by": needed_by.iter().map(ToString::to_string).collect::<Vec<_>>(),
        }),
        Problem::IndexMismatch { pack, detail } => json!({ "pack": pack, "detail": detail }),
        Problem::TamperedRef { hidden, reason } => json!({ "hidden": hidden, "reason": reason }),
        Problem::OrphanPack { pack } => json!({ "pack": pack }),
        Problem::StaleTmp { path } => {
            json!({ "path": output::path_json(path.as_os_str().as_encoded_bytes()) })
        }
    };
    value["type"] = json!(problem.kind());
    value["informational"] = json!(problem.is_informational());
    value
}

fn report_json(report: &VerifyReport) -> Value {
    json!({
        "packs": report.packs,
        "objects": report.objects,
        "snapshots": report.snapshots,
        "trees": report.trees,
        "refs": report.refs,
        "problems": report.problems.iter().map(problem_json).collect::<Vec<_>>(),
    })
}

fn rebuild_json(report: &RebuildReport) -> Value {
    let refs = match &report.refs {
        RefsSource::Copied { refs } => json!({ "source": "copied", "count": refs }),
        RefsSource::Heads { main, recovered } => json!({
            "source": "heads",
            "main": main.map(|id| id.to_string()),
            "recovered": recovered
                .iter()
                .map(|(name, id)| json!({ "name": name.as_str(), "snapshot": id.to_string() }))
                .collect::<Vec<_>>(),
        }),
    };
    json!({
        "backup": report.backup.as_ref().map(|path| output::path(path.as_os_str().as_encoded_bytes())),
        "backup_b64": report.backup.as_ref().map(|path| data_encoding::BASE64.encode(path.as_os_str().as_encoded_bytes())),
        "packs": report.packs,
        "objects": report.objects,
        "snapshots": report.snapshots,
        "skipped_packs": report
            .skipped_packs
            .iter()
            .map(|(pack, reason)| json!({ "pack": pack, "reason": reason }))
            .collect::<Vec<_>>(),
        "dropped_refs": report.dropped_refs,
        "config_defaulted": report.config_defaulted,
        "refs": refs,
    })
}
