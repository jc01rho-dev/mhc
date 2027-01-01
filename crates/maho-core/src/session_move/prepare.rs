use super::{
    bundle::RepositoryIdentity,
    landing_occupied::{LandingFile, MoveTargetOccupiedError, landing_file, refuse_second_session},
    move_ledger::{MoveLedger, MoveRecord},
    repository_check::{MoveRefusedError, is_checkout_of_repository},
};
use std::path::Path;

/// The session a `prepare` that names it brings, and the session folder its import will be given (senpi#6471):
/// `session_dir` is the folder `import` will be given, or the folder `cwd` lands in by default.
pub struct PrepareLanding<'a> {
    pub session_id: &'a str,
    pub session_file_name: &'a str,
    pub session_dir: &'a Path,
    /// The folder of all projects' session folders, looked through for a session that has the id already
    /// (senpi#10114 `refuseSecondSession`).
    pub sessions_root: Option<&'a Path>,
}

pub struct PrepareMoveOptions<'a> {
    pub ledger: &'a MoveLedger,
    pub move_id: &'a str,
    pub cwd: Option<&'a Path>,
    pub repository: Option<&'a RepositoryIdentity>,
    pub landing: Option<PrepareLanding<'a>>,
}

pub async fn prepare_move(options: PrepareMoveOptions<'_>) -> Result<MoveRecord, String> {
    let Some(cwd) = options.cwd else {
        return options
            .ledger
            .prepare(options.move_id)
            .await
            .map_err(|e| e.to_string());
    };
    if !is_checkout_of_repository(cwd, options.repository, None).await? {
        return Err(MoveRefusedError::new(cwd.to_string_lossy(), None).to_string());
    }
    if let Some(landing) = options.landing {
        let target = landing.session_dir.join(landing.session_file_name);
        if landing_file(&target, landing.session_id).await? == LandingFile::Occupied {
            return Err(MoveTargetOccupiedError::new(target.display()).to_string());
        }
        refuse_second_session(
            &target,
            landing.session_id,
            landing.session_dir,
            landing.sessions_root,
        )
        .await?;
    }
    options
        .ledger
        .prepare_for(options.move_id, Some(cwd))
        .await
        .map_err(|e| e.to_string())
}
