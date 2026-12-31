const seen = []

exports.record = (name, value) => {
  seen.push([name, value])
}
