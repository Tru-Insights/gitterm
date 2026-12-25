//! Transport for a native review's checkout marks. Preview is in-memory.
use gitterm_core::{
    remote::{protocol::v6 as pb, stage4_client::Stage4Session},
    review::viewed::ViewedMarks,
};
use std::{path::Path, sync::Arc};

#[cfg(test)]
type TestLoad = std::sync::Arc<dyn Fn(&Path) -> Result<ViewedMarks, String> + Send + Sync>;
#[cfg(test)]
type TestPatch =
    std::sync::Arc<dyn Fn(&Path, pb::ReviewMarkChange) -> Result<(), String> + Send + Sync>;

#[derive(Clone, Default)]
pub enum ReviewMarks {
    #[default]
    Memory,
    Agent(Arc<Stage4Session>),
    Unavailable,
    #[cfg(test)]
    Fixture {
        load: TestLoad,
        patch: TestPatch,
    },
}

impl ReviewMarks {
    pub(crate) async fn load(&self, checkout: &Path) -> Result<ViewedMarks, String> {
        match self {
            Self::Memory => Ok(ViewedMarks::default()),
            Self::Agent(session) => {
                let snapshot = session
                    .review_marks(checkout.to_string_lossy().into_owned())
                    .await
                    .map_err(|error| error.to_string())?;
                Ok(ViewedMarks {
                    checkouts: [(
                        snapshot.checkout,
                        snapshot
                            .marks
                            .into_iter()
                            .map(|mark| (mark.file, mark.content_id))
                            .collect(),
                    )]
                    .into(),
                })
            }
            Self::Unavailable => Err("The local agent's review marks are unavailable".into()),
            #[cfg(test)]
            Self::Fixture { load, .. } => load(checkout),
        }
    }

    pub(crate) async fn patch(
        &self,
        checkout: &Path,
        changes: Vec<pb::ReviewMarkChange>,
    ) -> Result<(), String> {
        match self {
            Self::Memory => Ok(()),
            Self::Agent(session) => session
                .patch_review_marks(checkout.to_string_lossy().into_owned(), changes)
                .await
                .map_err(|error| error.to_string()),
            Self::Unavailable => Err("The local agent's review marks are unavailable".into()),
            #[cfg(test)]
            Self::Fixture { patch, .. } => changes
                .into_iter()
                .try_for_each(|change| patch(checkout, change)),
        }
    }
}
