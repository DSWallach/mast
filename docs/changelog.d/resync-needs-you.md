# Re-sync questions surface in Needs You

- When documentation re-sync finds a discrepancy it cannot settle (who approved a change, what it covers, or whether it supersedes the pinned plan), each question is now raised as one Required Action on the project and listed in the project's re-sync details. This works when the run proposes no plan edit.
- A repeated check reuses the open request instead of adding another, and a failed retry keeps the questions. A run with no change and no question raises nothing.
- Your answer is recorded on the request and sent to the next re-sync as decision evidence. The pinned plan changes only through a proposed edit shown in the re-sync details.
- A question stays open until it is answered, or until a later successful check or an applied edit no longer needs it; Mast then closes it as superseded. A failed check keeps every open question. Closing a request without an answer means the question is not asked again.
- A re-sync job can now read `needsDecision`.
