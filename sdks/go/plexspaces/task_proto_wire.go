// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 PlexSpaces Contributors
//
// Manual protobuf wire decoding of plexspaces.tasks.v1.TaskRecord (the payload of the host-tasks
// task-get call), reusing the wire helpers of the other codecs. The caller's own spec (field 2)
// is skipped.

package plexspaces

// decodeTaskResultWire parses TaskResult: success (1), payload (2), error_message (3).
func decodeTaskResultWire(data []byte) (*TaskResult, error) {
	out := &TaskResult{}
	pos := 0
	for pos < len(data) {
		fn, wt, np, err := readTag(data, pos)
		if err != nil {
			return nil, err
		}
		pos = np
		switch {
		case fn == 1 && wt == 0:
			v, n, err := readVarint(data, pos)
			if err != nil {
				return nil, err
			}
			pos += n
			out.Success = v != 0
		case (fn == 2 || fn == 3) && wt == 2:
			sl, np, err := readLengthDelimited(data, pos)
			if err != nil {
				return nil, err
			}
			pos = np
			if fn == 2 {
				out.Payload = append([]byte{}, sl...)
			} else {
				out.ErrorMessage = string(sl)
			}
		default:
			if pos, err = skipField(data, pos, wt); err != nil {
				return nil, err
			}
		}
	}
	return out, nil
}

// decodeTaskRecordWire parses TaskRecord: task_id (1), status (3), attempts (4), result (5),
// tenant_id (6), namespace (7), submitted/started/finished_at (8-10).
func decodeTaskRecordWire(data []byte) (*TaskRecord, error) {
	out := &TaskRecord{}
	pos := 0
	for pos < len(data) {
		fn, wt, np, err := readTag(data, pos)
		if err != nil {
			return nil, err
		}
		pos = np
		if wt == 0 && (fn == 3 || fn == 4) {
			v, n, err := readVarint(data, pos)
			if err != nil {
				return nil, err
			}
			pos += n
			if fn == 3 {
				out.Status = TaskStatus(int32(v))
			} else {
				out.Attempts = uint32(v)
			}
			continue
		}
		if wt != 2 || fn < 1 || fn > 10 || fn == 2 {
			if pos, err = skipField(data, pos, wt); err != nil {
				return nil, err
			}
			continue
		}
		sl, np, err := readLengthDelimited(data, pos)
		if err != nil {
			return nil, err
		}
		pos = np
		switch fn {
		case 1:
			out.TaskID = string(sl)
		case 5:
			if out.Result, err = decodeTaskResultWire(sl); err != nil {
				return nil, err
			}
		case 6:
			out.TenantID = string(sl)
		case 7:
			out.Namespace = string(sl)
		case 8, 9, 10:
			ts, err := decodeTimestampWire(sl)
			if err != nil {
				return nil, err
			}
			switch fn {
			case 8:
				out.SubmittedAt = ts
			case 9:
				out.StartedAt = ts
			default:
				out.FinishedAt = ts
			}
		}
	}
	return out, nil
}
