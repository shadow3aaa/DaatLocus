import DL.Runtime

namespace DL.Runtime.SessionModel

/-- Session metadata is a projection of the append-only event trace. Worker
    scheduling remains keyed by the Core Actor; archive only affects listing. -/
structure Contract : Prop where
  renameVisible : ∀ s a title, sessionTitle (.renameSession a title :: s) a = title
  created : ∀ s a b, session (.newSession a b :: s) a =
    some ⟨a, "Session " ++ toString a.id, b, sessionStatus s a⟩
  moveVisible : ∀ s a b, sessionBinding (.moveSession a b :: s) a = b
  moveKeepsTitle : ∀ s a b, sessionTitle (.moveSession a b :: s) a = sessionTitle s a
  unboundHasNoFolder : ∀ s a, sessionBinding s a = .unbound → sessionFolder s a = none
  boundUsesProjectFolder : ∀ s a id, sessionBinding s a = .folder id → sessionFolder s a = projectFolder s id
  titleKeepsFolder : ∀ s a title, sessionFolder (.renameSession a title :: s) a = sessionFolder s a
  projectRenameKeepsSessionFolder : ∀ s a id name, sessionFolder (.renameProject id name :: s) a = sessionFolder s a
  archiveKeepsFolder : ∀ s a, sessionFolder (.archiveSession a :: s) a = sessionFolder s a
  archiveVisible : ∀ s a, sessionStatus (.archiveSession a :: s) a = .archived
  restoreVisible : ∀ s a, sessionStatus (.restoreSession a :: s) a = .active
  projectRenameVisible : ∀ s id name, projectName (.renameProject id name :: s) id = some name
  projectFolderCreated : ∀ s id name folder, projectFolder (.createProject id name folder :: s) id = some folder
  renameKeepsFolder : ∀ s id name p, projectFolder (.renameProject id name :: s) p = projectFolder s p
  projectRequiredForCreate : ∀ d s a id, Guard d s (.newSession a (.folder id)) → projectExists s id
  projectRequiredForMove : ∀ d s a id, Guard d s (.moveSession a (.folder id)) → projectExists s id
  archivePreservesCore : ∀ s a, sessionExists (.archiveSession a :: s) a = sessionExists s a
  archiveDoesNotBlockSubmission : ∀ s a k b,
    admissible (.archiveSession a :: s) a k b ↔ admissible s a k b

theorem verified : Contract := by
  constructor
  · intro; simp [sessionTitle]
  · intros; simp [session, sessionExists, createdCore, sessionTitle, sessionBinding, sessionStatus]
  · intros; simp [sessionBinding]
  · intros; rfl
  · intros; simp_all [sessionFolder]
  · intros; simp_all [sessionFolder]
  · intros; rfl
  · intros; rfl
  · intros; rfl
  · intro; simp [sessionStatus]
  · intro; simp [sessionStatus]
  · intro; simp [projectName]
  · intros; simp [projectFolder]
  · intros; rfl
  · exact fun _ _ _ _ g => g.2.2
  · exact fun _ _ _ _ g => g.2.2
  · intros; rfl
  · intros; rfl

end DL.Runtime.SessionModel
