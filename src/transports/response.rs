use crate::{
    error::{Error, Result},
    helpers,
    rpc::{Output, Value},
    RequestId,
};
use std::collections::HashMap;

// According to the jsonrpc specification batch responses can be returned in any order so we need to
// restore the intended order.
pub(super) fn handle_batch_response(ids: &[RequestId], outputs: Vec<Output>) -> Result<Vec<Result<Value>>> {
    if ids.len() != outputs.len() {
        return Err(Error::InvalidResponse("unexpected number of responses".to_string()));
    }
    let mut outputs = outputs
        .into_iter()
        .map(|output| Ok((id_of_output(&output)?, helpers::to_result_from_output(output))))
        .collect::<Result<HashMap<_, _>>>()?;
    ids.iter()
        .map(|id| {
            outputs
                .remove(id)
                .ok_or_else(|| Error::InvalidResponse(format!("batch response is missing id {}", id)))
        })
        .collect()
}

fn id_of_output(output: &Output) -> Result<RequestId> {
    match output.id() {
        jsonrpc_core::Id::Num(num) => {
            RequestId::try_from(*num).map_err(|_| Error::InvalidResponse("response id out of range".into()))
        }
        _ => Err(Error::InvalidResponse("response id is not u64".to_string())),
    }
}
