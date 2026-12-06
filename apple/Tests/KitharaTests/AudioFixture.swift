import Foundation

func makeSilentWav() throws -> URL {
    let dataSize = UInt32(16_000 * 2)
    var data = Data()
    func append(_ value: String) { data.append(contentsOf: Array(value.utf8)) }
    func append<T: FixedWidthInteger>(_ value: T) {
        withUnsafeBytes(of: value.littleEndian) { data.append(contentsOf: $0) }
    }
    append("RIFF"); append(36 + dataSize); append("WAVEfmt ")
    append(UInt32(16)); append(UInt16(1)); append(UInt16(1))
    append(UInt32(8_000)); append(UInt32(16_000)); append(UInt16(2)); append(UInt16(16))
    append("data"); append(dataSize)
    data.append(Data(count: Int(dataSize)))

    let url = FileManager.default.temporaryDirectory
        .appendingPathComponent("kithara-item-\(UUID().uuidString).wav")
    try data.write(to: url)
    return url
}
