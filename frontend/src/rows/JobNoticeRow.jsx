import { ContextNote } from './Notes.jsx';

/// The background-job notice row: the harness injects the settled job as a user turn, but the
/// operator never wrote it, so it reads as one short note instead of a user bubble.
function JobNoticeRow({ className, notice, text }) {
  return (
    <li className={className} role="note">
      <ContextNote
        icon="⏱"
        label={`background job ${notice.job_id} finished`}
        detail={notice.status}
        text={text}
        copyLabel="Copy this job notice"
      />
    </li>
  );
}

export default JobNoticeRow;
