//! Exception dispatch, unwinding, filters, and the type checks casts need.
//!
//! A throw unwinds across frames: each frame is asked for a `catch` that matches
//! the exception, then for a `finally`/`fault` that must run on the way out, and
//! is popped when it has neither. Handlers are entered by moving the frame's
//! instruction pointer, because handler code lives in the same method body.
//!
//! # The three handler kinds
//!
//! * A **catch** runs when its class token matches; it sees the exception on
//!   the evaluation stack.
//! * A **filter** runs *first*: its code decides in `endfilter` whether the
//!   handler that follows it applies, and a rejecting filter must resume the
//!   same search rather than abandon the frame. That is why [`FilterState`]
//!   carries the clause cursor to resume at.
//! * A **fault** runs only when an exception is unwinding — never on `leave`,
//!   which is the difference between it and `finally`.

use crate::cil::{ExceptionKind, Operand};
use crate::error::{ClrError, ClrResult};
use crate::heap::{ClrObject, GcId};
use crate::types::ClrValue;
use crate::vm::{ClrVm, Control, FilterState, HostBridge};

/// `System.Exception`'s message field, as [`crate::intrinsics`] lays it out.
pub(crate) const EXCEPTION_MESSAGE: usize = 0;
/// `System.Exception`'s inner-exception field.
pub(crate) const EXCEPTION_INNER: usize = 1;
/// `System.Exception`'s `HResult` field.
pub(crate) const EXCEPTION_HRESULT: usize = 2;
/// `System.Exception`'s stack-trace field.
pub(crate) const EXCEPTION_STACK_TRACE: usize = 3;

impl<H: HostBridge> ClrVm<H> {
    // ── throwing ─────────────────────────────────────────────────────────────

    pub(crate) fn throw(&mut self, _operand: &Operand) -> Result<(), Control> {
        let value = self.pop()?;
        let Some(id) = value.as_object() else {
            return Err(Control::Guest(self.allocate_exception(
                "System.NullReferenceException",
                "throw of a null reference",
            )));
        };
        Err(Control::Guest(id))
    }

    pub(crate) fn rethrow(&mut self) -> Result<(), Control> {
        let exception = self
            .frame()?
            .handler_exception
            .or(self.current_exception);
        match exception {
            Some(exception) => Err(Control::Guest(exception)),
            None => Err(Control::Error(ClrError::cil(
                "rethrow outside a catch handler",
            ))),
        }
    }

    /// Allocate an exception object with the standard four fields.
    pub(crate) fn allocate_exception(&mut self, type_name: &str, message: &str) -> GcId {
        let type_id = self.type_id_by_name(type_name);
        let message = self.allocate_string(message);
        let null = ClrValue::Null;
        self.heap.allocate(ClrObject::Instance {
            type_id,
            fields: vec![
                ClrValue::ObjectRef(message),
                null.clone(),
                ClrValue::I4(-2_147_024_676), // 0x80131500, COR_E_EXCEPTION
                null,
            ],
        })
    }

    /// Allocate an exception and turn it into an unwind request.
    pub(crate) fn raise(&mut self, type_name: &str, message: &str) -> Control {
        Control::Guest(self.allocate_exception(type_name, message))
    }

    // ── leaving a protected region ───────────────────────────────────────────

    pub(crate) fn leave(&mut self, operand: &Operand) -> Result<(), Control> {
        let target = self.branch_target(operand)?;
        let target = u32::try_from(target)
            .map_err(|_| Control::Error(ClrError::cil("leave target is negative")))?;

        // A `leave` out of a protected region runs that region's `finally`
        // first. A `fault` does not run: it is exception-only.
        let pending = {
            let frame = self.frame()?;
            let offset = frame.last_offset;
            frame
                .body
                .clauses
                .iter()
                .enumerate()
                .find(|(index, clause)| {
                    clause.covers(offset)
                        && matches!(clause.kind, ExceptionKind::Finally)
                        && !frame.finished_finallys.contains(index)
                })
                .map(|(index, clause)| (index, *clause))
        };

        let resume = {
            let frame = self.frame_mut()?;
            let index = frame.body.instruction_index(target).ok_or_else(|| {
                Control::Error(ClrError::cil(format!(
                    "leave target {target:#x} is not an instruction boundary"
                )))
            })?;
            frame.stack.clear();
            index
        };

        match pending {
            Some((index, clause)) => {
                let handler = self
                    .frame()?
                    .body
                    .instruction_index(clause.handler_offset)
                    .ok_or_else(|| {
                        Control::Error(ClrError::cil(format!(
                            "finally handler offset {:#x} is not an instruction",
                            clause.handler_offset
                        )))
                    })?;
                let frame = self.frame_mut()?;
                frame.finished_finallys.push(index);
                frame.ip = handler;
                frame.last_offset = clause.handler_offset;
                frame.resume_ip = Some(resume);
                frame.unwinding = None;
                frame.filter = None;
            }
            None => {
                self.frame_mut()?.ip = resume;
            }
        }
        Ok(())
    }

    pub(crate) fn end_finally(&mut self) -> Result<(), Control> {
        // `endfinally` closes one handler: either the exception keeps unwinding
        // in the frames below, or execution resumes at the saved `leave` target.
        let (unwinding, resume) = {
            let frame = self.frame_mut()?;
            (frame.unwinding.take(), frame.resume_ip.take())
        };
        if let Some(exception) = unwinding {
            // The handler ran; the search continues in this frame from the
            // clause after it, so an outer `catch` in the same method still
            // sees the exception.
            let from = self
                .frame()
                .ok()
                .and_then(|frame| frame.finished_finallys.last().copied())
                .map_or(0, |index| index.saturating_add(1));
            self.exception_cursor = from;
            return Err(Control::Guest(exception));
        }
        if let Some(resume) = resume {
            self.frame_mut()?.ip = resume;
        }
        Ok(())
    }

    /// `endfilter`: the running filter's verdict.
    pub(crate) fn end_filter(&mut self) -> Result<(), Control> {
        let accepted = self.pop()?.to_i8()? != 0;
        let (state, clause_ip) = {
            let frame = self.frame_mut()?;
            let state = frame.filter.take().ok_or_else(|| {
                Control::Error(ClrError::cil("endfilter outside a filter handler"))
            })?;
            let clause = frame.body.clauses.get(state.clause).copied();
            (state, clause)
        };
        let Some(clause) = clause_ip else {
            return Err(Control::Error(ClrError::cil(
                "endfilter names a clause that does not exist",
            )));
        };
        if accepted {
            let handler = self
                .frame()?
                .body
                .instruction_index(clause.handler_offset)
                .ok_or_else(|| {
                    Control::Error(ClrError::cil(format!(
                        "filter handler offset {:#x} is not an instruction",
                        clause.handler_offset
                    )))
                })?;
            let frame = self.frame_mut()?;
            frame.stack.clear();
            frame.ip = handler;
            frame.last_offset = clause.handler_offset;
            frame.handler_exception = Some(state.exception);
            frame.stack.push(ClrValue::ObjectRef(state.exception));
            return Ok(());
        }
        // The filter rejected this clause: keep looking from the next one.
        self.exception_cursor = state.clause.saturating_add(1);
        Err(Control::Guest(state.exception))
    }

    // ── dispatch ─────────────────────────────────────────────────────────────

    /// Find and enter the handler for `exception`, popping frames that cannot
    /// handle it.
    pub(crate) fn dispatch_exception(&mut self, exception: GcId) -> ClrResult<()> {
        let cursor = std::mem::take(&mut self.exception_cursor);
        self.dispatch_exception_from(exception, cursor)
    }

    /// Continue a search from clause `from` of the current frame.
    pub(crate) fn dispatch_exception_from(
        &mut self,
        exception: GcId,
        from: usize,
    ) -> ClrResult<()> {
        self.current_exception = Some(exception);
        let mut cursor = from;
        loop {
            if self.frames.is_empty() {
                return Err(ClrError::UnhandledException(
                    self.describe_exception(exception)?,
                ));
            }
            match self.decide_exception(exception, cursor)? {
                Decision::Catch(clause) => {
                    let ip = self
                        .frame()?
                        .body
                        .instruction_index(clause.handler_offset)
                        .ok_or_else(|| {
                            ClrError::cil(format!(
                                "catch handler offset {:#x} is not an instruction",
                                clause.handler_offset
                            ))
                        })?;
                    let frame = self
                        .frames
                        .last_mut()
                        .ok_or_else(|| ClrError::stack("catch handler with no frame to run in"))?;
                    frame.stack.clear();
                    frame.ip = ip;
                    frame.last_offset = clause.handler_offset;
                    frame.resume_ip = None;
                    frame.unwinding = None;
                    frame.filter = None;
                    frame.handler_exception = Some(exception);
                    frame.stack.push(ClrValue::ObjectRef(exception));
                    return Ok(());
                }
                Decision::Filter(index, clause) => {
                    let ExceptionKind::Filter { filter_offset } = clause.kind else {
                        return Err(ClrError::cil(format!(
                            "clause {index} is not a filter"
                        )));
                    };
                    let ip = self
                        .frame()?
                        .body
                        .instruction_index(filter_offset)
                        .ok_or_else(|| {
                            ClrError::cil(format!(
                                "filter offset {filter_offset:#x} is not an instruction"
                            ))
                        })?;
                    let offset = filter_offset;
                    let frame = self.frames.last_mut().ok_or_else(|| {
                        ClrError::stack("filter handler with no frame to run in")
                    })?;
                    frame.stack.clear();
                    frame.ip = ip;
                    frame.last_offset = offset;
                    frame.resume_ip = None;
                    frame.unwinding = None;
                    frame.handler_exception = Some(exception);
                    frame.filter = Some(FilterState {
                        exception,
                        clause: index,
                    });
                    frame.stack.push(ClrValue::ObjectRef(exception));
                    return Ok(());
                }
                Decision::Finally(index, clause) => {
                    let ip = self
                        .frame()?
                        .body
                        .instruction_index(clause.handler_offset)
                        .ok_or_else(|| {
                            ClrError::cil(format!(
                                "handler offset {:#x} is not an instruction",
                                clause.handler_offset
                            ))
                        })?;
                    let frame = self.frames.last_mut().ok_or_else(|| {
                        ClrError::stack("finally handler with no frame to run in")
                    })?;
                    frame.stack.clear();
                    frame.ip = ip;
                    frame.last_offset = clause.handler_offset;
                    frame.resume_ip = None;
                    frame.unwinding = Some(exception);
                    frame.finished_finallys.push(index);
                    frame.filter = None;
                    return Ok(());
                }
                Decision::Propagate => {
                    // The current frame is the last one this run owns: the
                    // exception leaves the run. Dropping frames below
                    // `unwind_floor` would hand the caller a stack it does not
                    // own, so the run ends here with the exception unhandled.
                    if self.frames.len() <= self.unwind_floor.saturating_add(1) {
                        // Describe first: the description carries the trace.
                        let description = self.describe_exception(exception)?;
                        while self.frames.len() > self.unwind_floor {
                            self.pop_frame();
                        }
                        // Park it as well: a nested run (`.cctor`, delegate
                        // entry) reports the boundary as an error, and its
                        // caller turns the parked exception back into an unwind
                        // in the frame that started the run.
                        self.pending_exception = Some(exception);
                        return Err(ClrError::UnhandledException(description));
                    }
                    self.pop_frame();
                    cursor = 0;
                }
            }
        }
    }

    /// Pick the handler for `exception` in the current frame, from clause
    /// `from` onwards.
    fn decide_exception(&mut self, exception: GcId, from: usize) -> ClrResult<Decision> {
        // The clause list is cloned out of the frame: matching a catch calls
        // back into the type system, which needs the VM mutably.
        let frame = self.frame()?;
        let offset = frame.last_offset;
        let clauses = frame.body.clauses.clone();
        let finished = frame.finished_finallys.clone();
        // The innermost protected region that covers the throw wins, so the
        // clauses are examined in declaration order and the first match is the
        // most deeply nested one the compiler emitted.
        for (index, clause) in clauses.iter().enumerate() {
            if index < from || !clause.covers(offset) {
                continue;
            }
            match clause.kind {
                ExceptionKind::Catch(type_token) => {
                    if self.exception_matches(exception, type_token)? {
                        return Ok(Decision::Catch(*clause));
                    }
                }
                ExceptionKind::Filter { .. } => {
                    return Ok(Decision::Filter(index, *clause));
                }
                ExceptionKind::Finally | ExceptionKind::Fault => {
                    if !finished.contains(&index) {
                        return Ok(Decision::Finally(index, *clause));
                    }
                }
            }
        }
        Ok(Decision::Propagate)
    }

    /// Whether `exception` is assignable to the catch clause's class token.
    fn exception_matches(&mut self, exception: GcId, type_token: u32) -> ClrResult<bool> {
        // A clause's `ClassToken` is a full `TypeDefOrRef` *token* (`0x02…`,
        // `0x01…`, `0x1B…`), not the coded index a signature carries: decoding
        // it as a coded index shifts the table id into the row and makes every
        // catch match every exception.
        let table = u8::try_from(type_token >> 24)
            .map_err(|_| ClrError::cil(format!("catch token {type_token:#010x} has no table")))?;
        let row = type_token & 0x00FF_FFFF;
        if table == 0 || row == 0 {
            return Ok(true);
        }
        let coded = crate::metadata::CodedToken { table, row };
        let module = self.frames.last().map_or(0, |frame| frame.method.module);
        let target = self.metadata(module)?.type_name_of(coded)?;
        let actual_type = self.heap.get(exception)?.type_id();
        let Some(actual_type) = actual_type else {
            return Ok(false);
        };
        let actual = self
            .types
            .name_of(actual_type)
            .map_or_else(String::new, str::to_owned);
        Ok(self.type_is_assignable(&actual, &target))
    }

    /// A human-readable `Type: message` for an unhandled exception.
    pub(crate) fn describe_exception(&mut self, exception: GcId) -> ClrResult<String> {
        let type_name = self
            .object_type_name(exception)
            .unwrap_or_else(|_| "System.Exception".to_owned());
        let message = self
            .heap
            .try_get(exception)
            .and_then(ClrObject::fields)
            .and_then(|fields| fields.get(EXCEPTION_MESSAGE))
            .and_then(ClrValue::as_object)
            .and_then(|id| self.string_value(id))
            .map(str::to_owned)
            .unwrap_or_default();
        Ok(format!("{type_name}: {message}"))
    }
}

/// What exception dispatch should do with the current frame.
pub(crate) enum Decision {
    Catch(crate::cil::ExceptionClause),
    Filter(usize, crate::cil::ExceptionClause),
    Finally(usize, crate::cil::ExceptionClause),
    Propagate,
}
